//! Azure Blob Storage.

mod blocks;
mod list;
mod signer;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, time::Duration};

use jiff::Timestamp;
use reqwest::{Method, RequestBuilder, header::HeaderMap};
use url::Url;

use super::{
    PresignedRequest, PutConditions, REQUEST_LIFETIME, Refusal, ResponseOverrides, StorageError,
    StoredFile, send,
    signing::{encode, encode_path},
    stored_file,
};
use crate::{config::BucketConfig, model::FileVersion};
use signer::{Grant, Permission, Signer};

pub use blocks::start_multipart;
pub use list::listed_blobs;

/// Every `PUT` of a whole file must name the kind of blob.
const BLOB_TYPE: (&str, &str) = ("x-ms-blob-type", "BlockBlob");

pub struct Azure<'a> {
    pub config: &'a BucketConfig,
    pub http: &'a reqwest::Client,
}

impl Azure<'_> {
    /// With an account key, Azure signs neither the size nor the checksum, nor any header.
    pub fn presign_put(
        &self,
        key: &str,
        conditions: PutConditions<'_>,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> PresignedRequest {
        let (blob_type, block_blob) = BLOB_TYPE;
        PresignedRequest {
            method: "PUT",
            url: self.presign_create(key, signed_at + lifetime).url(&[]),
            headers: BTreeMap::from([
                ("content-type", conditions.content_type.to_owned()),
                (blob_type, block_blob.to_owned()),
            ]),
        }
    }

    pub fn presign_get(
        &self,
        key: &str,
        version: Option<&FileVersion>,
        overrides: ResponseOverrides<'_>,
        expires_at: Timestamp,
    ) -> String {
        let version_id = version.and_then(|version| version.version_id.as_deref());
        let grant = Grant {
            permission: Permission::Read,
            blob: &self.blob(key),
            version_id,
            expires_at,
            overrides,
        };
        let query = version_id.map(|id| ("versionid", id));
        self.sign(&self.config.public_endpoint, &grant)
            .url(query.as_slice())
    }

    pub async fn stat(&self, key: &str) -> Result<Option<StoredFile>, StorageError> {
        let request = self.request(Method::HEAD, Permission::Read, key, &[]);
        let response = send(request).await?;
        if response.status().is_success() {
            return stored_blob(response.headers()).map(Some);
        }
        let refusal = Refusal::read(response).await;
        if refusal.is_missing_file() {
            Ok(None)
        } else {
            Err(refusal.into())
        }
    }

    pub fn read_request(&self, key: &str, version: &FileVersion) -> RequestBuilder {
        let Some(version_id) = &version.version_id else {
            let request = self.request(Method::GET, Permission::Read, key, &[]);
            return request.header("if-match", &version.etag);
        };
        let grant = Grant {
            permission: Permission::Read,
            blob: &self.blob(key),
            version_id: Some(version_id),
            expires_at: Timestamp::now() + REQUEST_LIFETIME,
            overrides: ResponseOverrides::default(),
        };
        let query = [("versionid", version_id.as_str())];
        self.http
            .get(self.sign(&self.config.endpoint, &grant).url(&query))
    }

    pub fn store_request(&self, key: &str) -> RequestBuilder {
        let (blob_type, block_blob) = BLOB_TYPE;
        self.request(Method::PUT, Permission::Write, key, &[])
            .header(blob_type, block_blob)
    }

    /// A presigned URL can also make snapshots of the file, and Azure refuses to delete a
    /// file without them.
    pub fn delete_request(&self, key: &str) -> RequestBuilder {
        self.request(Method::DELETE, Permission::Delete, key, &[])
            .header("x-ms-delete-snapshots", "include")
    }

    fn request(
        &self,
        method: Method,
        permission: Permission,
        key: &str,
        query: &[(&str, &str)],
    ) -> RequestBuilder {
        let grant = Grant {
            permission,
            blob: &self.blob(key),
            version_id: None,
            expires_at: Timestamp::now() + REQUEST_LIFETIME,
            overrides: ResponseOverrides::default(),
        };
        let url = self.sign(&self.config.endpoint, &grant).url(query);
        self.http.request(method, url)
    }

    /// For clients.
    fn presign_create(&self, key: &str, expires_at: Timestamp) -> SignedBlob {
        let grant = Grant {
            permission: Permission::Create,
            blob: &self.blob(key),
            version_id: None,
            expires_at,
            overrides: ResponseOverrides::default(),
        };
        self.sign(&self.config.public_endpoint, &grant)
    }

    fn sign(&self, endpoint: &Url, grant: &Grant<'_>) -> SignedBlob {
        let signer = Signer {
            account: &self.config.access_key_id,
            account_key: self.config.secret_access_key.expose(),
        };
        // The endpoint of a local server has a path, which is the name of the account.
        let endpoint = endpoint.as_str().trim_end_matches('/');
        SignedBlob {
            address: format!("{endpoint}/{}", encode_path(grant.blob)),
            signature: signer.sign(grant),
        }
    }

    fn blob(&self, key: &str) -> String {
        format!("{}/{key}", self.config.name)
    }
}

/// One signature is enough for all operations that its permission allows on the blob.
struct SignedBlob {
    address: String,
    /// As query parameters.
    signature: String,
}

impl SignedBlob {
    fn url(&self, query: &[(&str, &str)]) -> String {
        let Self { address, signature } = self;
        let query: String = query
            .iter()
            .map(|(name, value)| format!("{name}={}&", encode(value)))
            .collect();
        format!("{address}?{query}{signature}")
    }
}

/// A client can use a presigned URL for more than a plain `PUT`, and so make a file that would
/// change after the check, or that nobody can read. The check does not read every file, so this
/// must find them all. A file encrypted with a key of the client needs nothing here: Azure
/// refuses this request too.
fn stored_blob(headers: &HeaderMap) -> Result<StoredFile, StorageError> {
    // Until the end of a copy the file is empty, or has nothing but zeros.
    let copy_status = headers.get("x-ms-copy-status");
    let is_being_copied = copy_status.is_some_and(|status| status == "pending");
    // Once it has expired, the same URL can store another file.
    let expires = headers.contains_key("x-ms-expiry-time");
    // Also while it is moved to a tier that can be read, which takes hours.
    let tier = headers.get("x-ms-access-tier");
    let is_archived = tier.is_some_and(|tier| tier == "Archive");
    // Only its snapshots can be read.
    let is_incremental_copy = headers.contains_key("x-ms-incremental-copy");
    if is_being_copied || expires || is_archived || is_incremental_copy {
        return Err(StorageError::Unreadable);
    }
    let mut stored = stored_file(headers, Some("x-ms-version-id"))?;
    // It can also copy a file whose type it has cleared. That is no unreported type, but a wrong
    // one.
    stored.content_type.get_or_insert_default();
    Ok(stored)
}
