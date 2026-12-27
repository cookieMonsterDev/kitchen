//! Direct access to the buckets, for what clients cannot do with a presigned URL.

use std::time::Duration;

use base64::{Engine, prelude::BASE64_STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use reqwest::{Method, StatusCode, header::HeaderMap};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{api::send_file, server::is_image_tested};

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

/// Of the signatures.
const LIFETIME: Duration = Duration::from_secs(60);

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

pub const AZURITE: Bucket = Bucket {
    alias: "azure",
    public_endpoint: "http://127.0.0.1:50000/devstoreaccount1",
    container_endpoint: "http://azurite:10000/devstoreaccount1",
    region: "",
    access_key_id: "devstoreaccount1",
    secret_access_key: "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/\
                        K1SZFPTOtr/KBHBeksoGMGw==",
};

impl Bucket {
    /// The TOML of this bucket in `SOUS_FILES_BUCKETS`.
    pub fn config(&self, options: &str) -> String {
        let endpoint = if is_image_tested() {
            self.container_endpoint
        } else {
            self.public_endpoint
        };
        self.config_at(endpoint, options)
    }

    /// The same for a server that reaches the bucket at another endpoint.
    pub fn config_at(&self, endpoint: &str, options: &str) -> String {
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
            // Azure requires it, and the others ignore it.
            .header("x-ms-blob-type", "BlockBlob")
            .body(file.to_vec())
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
    }

    /// Removes the content type of a file at Azure.
    pub async fn clear_content_type(&self, key: &str) {
        let response = reqwest::Client::new()
            .put(self.signed_url(&Method::PUT, key, "&comp=properties"))
            .header("content-length", 0)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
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

    /// The keys of the stored files that start with `prefix`, of an S3 server.
    pub async fn keys(&self, prefix: &str) -> Vec<String> {
        let query = format!("&list-type=2&prefix={}", encode(prefix));
        let response = reqwest::get(self.signed_url(&Method::GET, "", &query)).await;
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {query}");
        let list = response.text().await.unwrap();
        let files = list.split("<Contents>").skip(1);
        files.map(|xml| element(xml, "Key")).collect()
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

    /// Sends a part to its presigned URL, to Azurite with a signature of the tests. It does not
    /// know yet that the permission in the presigned URL is enough for a part since version
    /// 2026-04-06. This checks that it finds nothing else wrong with the URL.
    pub async fn send_part(&self, key: &str, part: &Value, file: &[u8]) {
        if self.alias != AZURITE.alias {
            assert_eq!(send_file(part, file).await, 200);
            return;
        }
        let http = reqwest::Client::new();
        let url = part["url"].as_str().unwrap();
        let refused = http.put(url).body(file.to_vec()).send().await.unwrap();
        let code = &refused.headers()["x-ms-error-code"];
        assert_eq!(code, "AuthorizationPermissionMismatch");

        let (_, query) = url.split_once('?').unwrap();
        let (block, _) = query.split_once("&sv=").unwrap();
        let url = self.signed_url(&Method::PUT, key, &format!("&{block}"));
        let response = http.put(url).body(file.to_vec()).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    /// `more_query` starts with `&`.
    fn signed_url(&self, method: &Method, key: &str, more_query: &str) -> String {
        let query = if self.alias == AZURITE.alias {
            self.azure_signature(method, key) + more_query
        } else {
            self.aws_signature(method, key, more_query)
        };
        format!("{}?{query}", self.url(key))
    }

    /// A service SAS for one blob.
    fn azure_signature(&self, method: &Method, key: &str) -> String {
        const VERSION: &str = "2020-12-06";
        let permission = match *method {
            Method::PUT => "w",
            Method::DELETE => "d",
            _ => "r",
        };
        let expiry = (Timestamp::now() + LIFETIME).strftime("%Y-%m-%dT%H:%M:%SZ");
        let blob = format!("/blob/{}/{NAME}/{key}", self.access_key_id);
        let text_to_sign =
            format!("{permission}\n\n{expiry}\n{blob}\n\n\n\n{VERSION}\nb\n\n\n\n\n\n\n");
        let account_key = BASE64_STANDARD.decode(self.secret_access_key).unwrap();
        let signature = BASE64_STANDARD.encode(hmac_sha256(&account_key, &text_to_sign));
        format!(
            "sv={VERSION}&se={expiry}&sr=b&sp={permission}&sig={}",
            encode(&signature)
        )
    }

    /// AWS Signature Version 4 in the query, which every S3 server accepts. The names in
    /// `more_query` must sort after `X-Amz-`, as those with small letters do.
    fn aws_signature(&self, method: &Method, key: &str, more_query: &str) -> String {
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
        format!("{query}&X-Amz-Signature={signature}")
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
