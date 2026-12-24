use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;
use url::Url;

use super::secret::Secret;
use crate::content_type::ContentTypePattern;

/// The largest file one `PUT` can store at S3 and most compatible providers, and also the
/// largest part of a multipart upload.
pub const MAX_SINGLE_PUT_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Most parts of a multipart upload. Every provider lists this many in one answer.
pub const MAX_PARTS: u64 = 1000;

const MAX_FILE_BYTES: u64 = MAX_PARTS * MAX_SINGLE_PUT_BYTES;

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
}

#[derive(Clone, Debug)]
pub struct BucketConfig {
    pub provider: Provider,
    /// The provider's name of the bucket. Clients know it only by its alias.
    pub name: String,
    pub region: String,
    /// Where this server reaches the provider.
    pub endpoint: Url,
    /// Where clients reach it, used in presigned URLs.
    pub public_endpoint: Url,
    pub access_key_id: String,
    pub secret_access_key: Secret,
    pub max_file_bytes: u64,
    /// Accepted content types. Empty means all.
    pub content_types: Vec<ContentTypePattern>,
    pub keeps_rejected: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BucketEntry {
    provider: Provider,
    bucket: String,
    region: Option<String>,
    endpoint: Option<Url>,
    public_endpoint: Option<Url>,
    access_key_id: String,
    secret_access_key: Secret,
    max_file_bytes: Option<u64>,
    #[serde(default)]
    content_types: Vec<ContentTypePattern>,
    #[serde(default)]
    keep_rejected: bool,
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
    let default_region = match entry.provider {
        Provider::R2 | Provider::Gcs => Some("auto"),
        Provider::Seaweedfs | Provider::Ceph => Some("us-east-1"),
        Provider::Garage => Some("garage"),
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
        Provider::R2 | Provider::Seaweedfs | Provider::Garage | Provider::Ceph => None,
    };
    let endpoint = match (entry.endpoint, default_endpoint) {
        (Some(endpoint), _) => endpoint,
        (None, Some(text)) => Url::parse(&text).map_err(|_| "region is invalid")?,
        (None, None) => return Err("endpoint is required for this provider".to_owned()),
    };
    let public_endpoint = entry.public_endpoint.unwrap_or_else(|| endpoint.clone());
    for url in [&endpoint, &public_endpoint] {
        let is_origin = matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.path() == "/"
            && url.query().is_none()
            && url.username().is_empty();
        if !is_origin {
            return Err("an endpoint must look like https://host or http://host:port".to_owned());
        }
    }
    let max_file_bytes = entry.max_file_bytes.unwrap_or(MAX_SINGLE_PUT_BYTES);
    if !(1..=MAX_FILE_BYTES).contains(&max_file_bytes) {
        return Err(format!(
            "max_file_bytes must be between 1 and {MAX_FILE_BYTES}"
        ));
    }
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
    })
}
