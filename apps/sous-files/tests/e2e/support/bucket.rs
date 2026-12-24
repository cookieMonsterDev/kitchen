//! Direct access to the buckets, for what clients cannot do with a presigned URL.

use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use reqwest::{Method, StatusCode, header::HeaderMap};
use sha2::{Digest, Sha256};

use super::server::is_image_tested;

/// A bucket of `compose.test.yaml`.
pub struct Bucket {
    /// Its alias in the configuration of the server, and the name of its `provider`.
    pub alias: &'static str,
    /// Where the tests reach it.
    pub public_endpoint: &'static str,
    /// Where containers of the same network reach it.
    container_endpoint: &'static str,
    region: &'static str,
    access_key_id: &'static str,
    pub secret_access_key: &'static str,
}

/// A part of a multipart upload, with its fields as they are in the XML of the provider.
pub struct Part {
    pub number: String,
    etag: String,
}

const NAME: &str = "files";

pub const SEAWEEDFS: Bucket = Bucket {
    alias: "seaweedfs",
    public_endpoint: "http://127.0.0.1:58333",
    container_endpoint: "http://seaweedfs:8333",
    region: "us-east-1",
    access_key_id: "test-access",
    secret_access_key: "test-secret",
};

pub const GARAGE: Bucket = Bucket {
    alias: "garage",
    public_endpoint: "http://127.0.0.1:53900",
    container_endpoint: "http://garage:3900",
    region: "garage",
    access_key_id: "GK000000000000000000000000",
    secret_access_key: "1111111111111111111111111111111111111111111111111111111111111111",
};

impl Bucket {
    /// The TOML of this bucket in `SOUS_FILES_BUCKETS`.
    pub fn config(&self, options: &str) -> String {
        let endpoint = if is_image_tested() {
            self.container_endpoint
        } else {
            self.public_endpoint
        };
        format!(
            "provider = \"{}\"\nbucket = \"{NAME}\"\nendpoint = \"{endpoint}\"\n\
             public_endpoint = \"{}\"\naccess_key_id = \"{}\"\nsecret_access_key = \"{}\"\n\
             {options}\n",
            self.alias, self.public_endpoint, self.access_key_id, self.secret_access_key,
        )
    }

    /// The start of every presigned URL for `key`.
    pub fn url(&self, key: &str) -> String {
        format!("{}{}", self.public_endpoint, path(key))
    }

    /// Stores a file without any of the conditions of a presigned request.
    pub async fn put(&self, key: &str, content_type: &str, file: &[u8]) {
        let response = reqwest::Client::new()
            .put(self.signed_url(&Method::PUT, key, ""))
            .header("content-type", content_type)
            .body(file.to_vec())
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
    }

    /// The content type and the bytes of a stored file.
    pub async fn get(&self, key: &str) -> (String, Vec<u8>) {
        let url = self.signed_url(&Method::GET, key, "");
        let response = reqwest::get(url).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {key}");
        let content_type = response.headers()["content-type"].to_str().unwrap();
        let content_type = content_type.to_owned();
        (content_type, response.bytes().await.unwrap().to_vec())
    }

    /// The headers of a stored file, or `None` when the key is free.
    pub async fn head(&self, key: &str) -> Option<HeaderMap> {
        let url = self.signed_url(&Method::HEAD, key, "");
        let response = reqwest::Client::new().head(url).send().await.unwrap();
        match response.status() {
            StatusCode::NOT_FOUND => None,
            StatusCode::OK => Some(response.headers().clone()),
            status => panic!("HEAD {key} answered {status}"),
        }
    }

    pub async fn etag(&self, key: &str) -> String {
        let headers = self.head(key).await.expect("the file is stored");
        headers["etag"].to_str().unwrap().to_owned()
    }

    pub async fn delete(&self, key: &str) {
        let url = self.signed_url(&Method::DELETE, key, "");
        let response = reqwest::Client::new().delete(url).send().await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
    }

    /// The parts the bucket keeps for a multipart upload, or `None` when it knows no such
    /// upload, for example because the parts were joined or aborted.
    pub async fn parts(&self, key: &str, multipart_id: &str) -> Option<Vec<Part>> {
        let query = format!("&uploadId={multipart_id}");
        let url = self.signed_url(&Method::GET, key, &query);
        let response = reqwest::get(url).await.unwrap();
        match response.status() {
            StatusCode::NOT_FOUND => return None,
            status => assert_eq!(status, StatusCode::OK, "GET {key}"),
        }
        let list = response.text().await.unwrap();
        let part = |xml| Part {
            number: element(xml, "PartNumber"),
            etag: element(xml, "ETag"),
        };
        Some(list.split("<Part>").skip(1).map(part).collect())
    }

    /// Joins the parts of a multipart upload to its file.
    pub async fn join(&self, key: &str, multipart_id: &str) {
        let parts = self.parts(key, multipart_id).await.unwrap();
        let parts = parts.into_iter().map(|Part { number, etag }| {
            format!("<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>")
        });
        let parts: String = parts.collect();
        let query = format!("&uploadId={multipart_id}");
        let response = reqwest::Client::new()
            .post(self.signed_url(&Method::POST, key, &query))
            .body(format!(
                "<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "POST {key}");
    }

    /// Signs with AWS Signature Version 4 in the query, which every S3 server accepts.
    /// `more_query` starts with `&`. Its names must sort after `X-Amz-`, as those with small
    /// letters do.
    fn signed_url(&self, method: &Method, key: &str, more_query: &str) -> String {
        const LIFETIME: Duration = Duration::from_secs(60);
        let time = Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();
        let date = &time[..8];
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={time}\
             &X-Amz-Expires={}&X-Amz-SignedHeaders=host{more_query}",
            encode(&format!("{}/{scope}", self.access_key_id)),
            LIFETIME.as_secs(),
        );
        let host = self.public_endpoint.trim_start_matches("http://");
        let canonical_request = format!(
            "{method}\n{}\n{query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD",
            path(key)
        );
        let text_to_sign = format!(
            "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical_request))
        );
        let secret = format!("AWS4{}", self.secret_access_key).into_bytes();
        let signing_key = [date, self.region, "s3", "aws4_request"]
            .into_iter()
            .fold(secret, |key, part| hmac_sha256(&key, part));
        let signature = hex::encode(hmac_sha256(&signing_key, &text_to_sign));
        format!("{}?{query}&X-Amz-Signature={signature}", self.url(key))
    }
}

fn element(xml: &str, name: &str) -> String {
    let (_, rest) = xml.split_once(&format!("<{name}>")).unwrap();
    let (text, _) = rest.split_once(&format!("</{name}>")).unwrap();
    text.to_owned()
}

fn path(key: &str) -> String {
    let segments: Vec<_> = key.split('/').map(encode).collect();
    format!("/{NAME}/{}", segments.join("/"))
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn hmac_sha256(key: &[u8], text: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}
