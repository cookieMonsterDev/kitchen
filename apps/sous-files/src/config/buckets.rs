use std::collections::{BTreeMap, HashMap};

use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Deserializer};
use url::Url;

use super::{
    api_keys::{SecretHash, parse_hash},
    env::expected,
    secret::Secret,
};
use crate::content_type::ContentTypePattern;

/// The largest file one `PUT` can store at S3 and most compatible providers, and also the
/// largest part of a multipart upload.
const MAX_SINGLE_PUT_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// The largest part at Azure. One `PUT` of a whole file could store 1000 MiB more there, but a
/// single limit is easier to explain.
const MAX_AZURE_PUT_BYTES: u64 = 4000 * 1024 * 1024;

/// Most parts of a multipart upload. Every provider lists this many in one answer.
pub const MAX_PARTS: u64 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Aws,
    R2,
    B2,
    Spaces,
    Wasabi,
    Seaweedfs,
    Garage,
    Ceph,
    Gcs,
    Azure,
}

impl Provider {
    /// The largest file one `PUT` can store, and also the largest part of a multipart upload.
    pub fn max_put_bytes(self) -> u64 {
        match self {
            Self::Azure => MAX_AZURE_PUT_BYTES,
            _ => MAX_SINGLE_PUT_BYTES,
        }
    }

    /// Whether a presigned URL is valid only for the promised content type.
    pub fn enforces_content_type(self) -> bool {
        self != Self::Azure
    }
}

#[derive(Clone, Debug)]
pub struct BucketConfig {
    pub provider: Provider,
    /// The provider's name of the bucket, which Azure calls a container. Clients know it only
    /// by its alias.
    pub name: String,
    /// Empty for Azure, where requests name none.
    pub region: String,
    /// Where a node reaches the provider.
    pub endpoint: Url,
    /// Where clients reach it, used in presigned URLs.
    pub public_endpoint: Url,
    /// The name of the storage account at Azure.
    pub access_key_id: String,
    /// The account key in base64 at Azure.
    pub secret_access_key: Secret,
    pub max_file_bytes: u64,
    /// Accepted content types. Empty means all.
    pub content_types: Vec<ContentTypePattern>,
    pub keeps_rejected: bool,
    /// Of the token that senders of bucket events must have. `None` refuses all events.
    pub event_token_sha256: Option<SecretHash>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BucketEntry {
    provider: Provider,
    bucket: String,
    region: Option<String>,
    #[serde(default, deserialize_with = "optional_url")]
    endpoint: Option<Url>,
    #[serde(default, deserialize_with = "optional_url")]
    public_endpoint: Option<Url>,
    access_key_id: String,
    secret_access_key: Secret,
    max_file_bytes: Option<u64>,
    #[serde(default)]
    content_types: Vec<ContentTypePattern>,
    #[serde(default)]
    keep_rejected: bool,
    event_token_sha256: Option<String>,
}

/// The error of `Url` itself would quote the text.
fn optional_url<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Url>, D::Error> {
    let text = String::deserialize(deserializer)?;
    Url::parse(&text)
        .map(Some)
        .map_err(|_| expected("a URL such as https://host"))
}

/// Buckets by alias.
pub fn resolve(
    entries: BTreeMap<String, BucketEntry>,
) -> Result<BTreeMap<String, BucketConfig>, String> {
    if entries.is_empty() {
        return Err("needs at least one bucket".to_owned());
    }
    let buckets: BTreeMap<_, _> = entries
        .into_iter()
        .map(|(alias, entry)| {
            let bucket =
                resolve_entry(entry).map_err(|problem| format!("bucket {alias}: {problem}"))?;
            Ok((alias, bucket))
        })
        .collect::<Result<_, String>>()?;

    // Each alias keeps its own record of which keys are taken. With two for one bucket, a
    // rejected upload could delete the verified file of another.
    let mut aliases = HashMap::new();
    for (alias, bucket) in &buckets {
        if let Some(other) = aliases.insert((&bucket.endpoint, &bucket.name), alias) {
            return Err(format!("bucket {alias}: {other} is the same bucket"));
        }
    }
    Ok(buckets)
}

fn resolve_entry(entry: BucketEntry) -> Result<BucketConfig, String> {
    let is_azure = entry.provider == Provider::Azure;
    if is_azure {
        check_azure(&entry)?;
    }
    let default_region = match entry.provider {
        Provider::R2 | Provider::Gcs => Some("auto"),
        Provider::Seaweedfs | Provider::Ceph => Some("us-east-1"),
        Provider::Garage => Some("garage"),
        Provider::Azure => Some(""),
        Provider::Aws | Provider::B2 | Provider::Spaces | Provider::Wasabi => None,
    };
    let region = entry
        .region
        .or(default_region.map(str::to_owned))
        .ok_or("region is required for this provider")?;
    let default_endpoint = match entry.provider {
        Provider::Aws => Some(format!("https://s3.{region}.amazonaws.com")),
        Provider::B2 => Some(format!("https://s3.{region}.backblazeb2.com")),
        Provider::Spaces => Some(format!("https://{region}.digitaloceanspaces.com")),
        Provider::Wasabi => Some(format!("https://s3.{region}.wasabisys.com")),
        Provider::Gcs => Some("https://storage.googleapis.com".to_owned()),
        Provider::Azure => {
            let account = &entry.access_key_id;
            Some(format!("https://{account}.blob.core.windows.net"))
        }
        Provider::R2 | Provider::Seaweedfs | Provider::Garage | Provider::Ceph => None,
    };
    let endpoint = match (entry.endpoint, default_endpoint) {
        (Some(endpoint), _) => endpoint,
        (None, Some(text)) => Url::parse(&text).map_err(|_| "region is invalid")?,
        (None, None) => return Err("endpoint is required for this provider".to_owned()),
    };
    let public_endpoint = entry.public_endpoint.unwrap_or_else(|| endpoint.clone());
    // Local servers for Azure have the name of the account there.
    let account_path = format!("/{}", entry.access_key_id);
    for url in [&endpoint, &public_endpoint] {
        let is_origin = matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && (url.path() == "/" || (is_azure && url.path() == account_path))
            && url.query().is_none()
            && url.username().is_empty();
        if !is_origin {
            let account = if is_azure { "/account" } else { "" };
            return Err(format!(
                "an endpoint must look like https://host or http://host:port{account}"
            ));
        }
    }
    let max_file_bytes = entry.max_file_bytes.unwrap_or(MAX_SINGLE_PUT_BYTES);
    let limit = MAX_PARTS * entry.provider.max_put_bytes();
    if !(1..=limit).contains(&max_file_bytes) {
        return Err(format!("max_file_bytes must be between 1 and {limit}"));
    }
    let event_token_sha256 = entry
        .event_token_sha256
        .map(|hash| parse_hash("event_token_sha256", &hash))
        .transpose()?;
    Ok(BucketConfig {
        provider: entry.provider,
        name: entry.bucket,
        region,
        endpoint,
        public_endpoint,
        access_key_id: entry.access_key_id,
        secret_access_key: entry.secret_access_key,
        max_file_bytes,
        content_types: entry.content_types,
        keeps_rejected: entry.keep_rejected,
        event_token_sha256,
    })
}

fn check_azure(entry: &BucketEntry) -> Result<(), &'static str> {
    if entry.region.is_some() {
        return Err("region must not be set for this provider");
    }
    let is_account_name = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if !entry.access_key_id.bytes().all(is_account_name) || entry.access_key_id.is_empty() {
        return Err("access_key_id must be the name of the storage account");
    }
    let key = BASE64_STANDARD.decode(entry.secret_access_key.expose());
    if key.is_err() {
        return Err("secret_access_key must be the account key in base64");
    }
    Ok(())
}
