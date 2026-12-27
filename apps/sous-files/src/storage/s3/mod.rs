//! S3 and the providers that speak its protocol, including Google Cloud Storage.

mod list;
mod multipart;
mod protocol;
mod signer;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, time::Duration};

use jiff::Timestamp;
use reqwest::{
    Method, RequestBuilder, StatusCode,
    header::{ACCEPT_ENCODING, IF_MATCH, RANGE},
};

use super::{
    PresignedRequest, PutConditions, REQUEST_LIFETIME, Refusal, ResponseOverrides, SHA256_HEADER,
    StorageError, StoredFile, send, signing::encode_path, stored_file,
};
use crate::{
    config::{BucketConfig, Provider},
    model::FileVersion,
};
use signer::{Credentials, Signer};

pub use list::listed_keys;
pub use multipart::JOIN_TIMEOUT;
pub use protocol::Protocol;

pub struct S3<'a> {
    pub config: &'a BucketConfig,
    pub protocol: Protocol,
    pub http: &'a reqwest::Client,
}

impl S3<'_> {
    pub fn presign_put(
        &self,
        key: &str,
        conditions: PutConditions<'_>,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> PresignedRequest {
        let PutConditions {
            content_type,
            size,
            checksum_sha256,
        } = conditions;
        let mut headers = BTreeMap::from([("content-type", content_type.to_owned())]);
        if let Some((name, value)) = self.protocol.create_only {
            headers.insert(name, value.to_owned());
        }
        if let Some(checksum) = checksum_sha256
            && self.protocol.has_sha256
        {
            headers.insert(SHA256_HEADER, checksum.to_owned());
        }
        let signer = self.signer(signed_at);
        self.presign_bytes(
            &signer,
            &self.encoded_path(key),
            &[],
            headers,
            size,
            lifetime,
        )
    }

    /// Presigns a `PUT` of exactly `size` bytes.
    fn presign_bytes(
        &self,
        signer: &Signer,
        encoded_path: &str,
        query: &[(&str, &str)],
        mut headers: BTreeMap<&'static str, String>,
        size: u64,
        lifetime: Duration,
    ) -> PresignedRequest {
        if self.is_google() {
            // Google documents this limit, but not the effect of a signed Content-Length.
            headers.insert("x-goog-content-length-range", format!("{size},{size}"));
        } else {
            headers.insert("content-length", size.to_string());
        }
        let url = signer.presign(
            &signer::Request {
                method: "PUT",
                endpoint: &self.config.public_endpoint,
                encoded_path,
                query,
                headers: &headers,
            },
            lifetime,
        );
        headers.remove("content-length");
        PresignedRequest {
            method: "PUT",
            url,
            headers,
        }
    }

    pub fn presign_get(
        &self,
        key: &str,
        version: Option<&FileVersion>,
        overrides: ResponseOverrides<'_>,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> String {
        let parameters = [
            ("response-cache-control", overrides.cache_control),
            (
                "response-content-disposition",
                overrides.content_disposition,
            ),
            ("response-content-type", overrides.content_type),
        ];
        let query: Vec<_> = parameters
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?)))
            .chain(version.and_then(|version| self.version_parameter(version)))
            .collect();
        self.signer(signed_at).presign(
            &signer::Request {
                method: "GET",
                endpoint: &self.config.public_endpoint,
                encoded_path: &self.encoded_path(key),
                query: &query,
                headers: &BTreeMap::new(),
            },
            lifetime,
        )
    }

    pub async fn is_taken(&self, key: &str) -> Result<bool, StorageError> {
        let response = send(self.request(Method::HEAD, key, &[])).await?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(false),
            status if status.is_success() => Ok(true),
            _ => Err(Refusal::read(response).await.into()),
        }
    }

    pub async fn stat(&self, key: &str) -> Result<Option<StoredFile>, StorageError> {
        let mut headers = BTreeMap::new();
        if self.protocol.has_sha256 {
            headers.insert("x-amz-checksum-mode", "ENABLED".to_owned());
        }
        let request = self.signed_request(Method::HEAD, &self.encoded_path(key), &[], &headers);
        let response = send(self.for_stored_bytes(request)).await?;
        let status = response.status();
        if status.is_success() {
            let names = self.protocol.version_id.as_ref();
            return stored_file(response.headers(), names.map(|names| names.header)).map(Some);
        }
        if !status.is_client_error() {
            return Err(Refusal::read(response).await.into());
        }

        // The answer to HEAD has no body, so a missing key looks like a missing bucket, and
        // a wrong secret like a missing permission. The answer to GET names the reason.
        let request = self.request(Method::GET, key, &[]);
        let response = send(request.header(RANGE, "bytes=0-0")).await?;
        if response.status().is_success() {
            let problem = format!("it answered HEAD with {status}, but GET succeeded");
            return Err(StorageError::Unavailable(problem));
        }
        let refusal = Refusal::read(response).await;
        if refusal.is_missing_file() {
            Ok(None)
        } else {
            Err(refusal.into())
        }
    }

    pub fn read_request(&self, key: &str, version: &FileVersion) -> RequestBuilder {
        let request = match self.version_parameter(version) {
            Some(parameter) => self.request(Method::GET, key, &[parameter]),
            None => {
                let request = self.request(Method::GET, key, &[]);
                request.header(IF_MATCH, &version.etag)
            }
        };
        self.for_stored_bytes(request)
    }

    /// The query parameter that selects the version. `None` when only its ETag identifies it.
    fn version_parameter<'a>(&self, version: &'a FileVersion) -> Option<(&'static str, &'a str)> {
        let names = self.protocol.version_id.as_ref()?;
        Some((names.parameter, version.version_id.as_deref()?))
    }

    /// Further headers need no signature, unless they are the provider's own. A proxy, such as
    /// Google's, may change them on the way.
    pub fn request(&self, method: Method, key: &str, query: &[(&str, &str)]) -> RequestBuilder {
        self.signed_request(method, &self.encoded_path(key), query, &BTreeMap::new())
    }

    fn signed_request(
        &self,
        method: Method,
        encoded_path: &str,
        query: &[(&str, &str)],
        headers: &BTreeMap<&'static str, String>,
    ) -> RequestBuilder {
        let signed = signer::Request {
            method: method.as_str(),
            endpoint: &self.config.endpoint,
            encoded_path,
            query,
            headers,
        };
        let signer = self.signer(Timestamp::now());
        // Google accepts a presigned `POST` only for uploads of its own kind.
        let (url, signature) = if self.is_google() && method == Method::POST {
            let (url, signature) = signer.sign(&signed);
            (url, signature.to_vec())
        } else {
            let url = signer.presign(&signed, REQUEST_LIFETIME);
            (url, Vec::new())
        };
        let mut request = self.http.request(method, url);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        for (name, value) in signature {
            request = request.header(name, value);
        }
        request
    }

    fn signer(&self, time: Timestamp) -> Signer {
        let credentials = Credentials {
            dialect: self.protocol.dialect,
            region: &self.config.region,
            access_key_id: &self.config.access_key_id,
            secret_access_key: self.config.secret_access_key.expose(),
        };
        Signer::new(&credentials, time)
    }

    /// The bucket is part of the path, because not every self-hosted provider has a host
    /// name for each bucket.
    fn encoded_path(&self, key: &str) -> String {
        encode_path(&format!("/{}/{key}", self.config.name))
    }

    fn is_google(&self) -> bool {
        self.config.provider == Provider::Gcs
    }

    /// Google decompresses files stored with `Content-Encoding: gzip`, and then leaves out
    /// their size, unless the reader accepts gzip.
    fn for_stored_bytes(&self, request: RequestBuilder) -> RequestBuilder {
        if self.is_google() {
            request.header(ACCEPT_ENCODING, "gzip")
        } else {
            request
        }
    }
}
