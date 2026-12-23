use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use serde::Deserialize;

pub type SecretHash = [u8; 32];

#[derive(Clone, Debug)]
pub struct ApiKey {
    /// The name of the key, stored with its uploads.
    pub id: String,
    pub secret_sha256: SecretHash,
    pub buckets: BTreeSet<String>,
    /// Empty means every key.
    pub key_prefixes: Vec<String>,
    pub requests_per_second: NonZeroU32,
    pub max_waiting_uploads: u32,
    pub max_waiting_uploads_per_owner: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiKeyEntry {
    secret_sha256: String,
    buckets: BTreeSet<String>,
    #[serde(default)]
    key_prefixes: Vec<String>,
    #[serde(default = "default_requests_per_second")]
    requests_per_second: NonZeroU32,
    #[serde(default = "default_max_waiting_uploads")]
    max_waiting_uploads: u32,
    #[serde(default = "default_max_waiting_uploads_per_owner")]
    max_waiting_uploads_per_owner: u32,
}

fn default_requests_per_second() -> NonZeroU32 {
    super::non_zero(100)
}

fn default_max_waiting_uploads() -> u32 {
    10_000
}

fn default_max_waiting_uploads_per_owner() -> u32 {
    100
}

/// Checks the keys against the configured bucket aliases.
pub fn resolve<'a>(
    entries: BTreeMap<String, ApiKeyEntry>,
    bucket_aliases: impl Iterator<Item = &'a String> + Clone,
) -> Result<Vec<ApiKey>, String> {
    if entries.is_empty() {
        return Err("needs at least one API key".to_owned());
    }
    let mut hashes = BTreeSet::new();
    entries
        .into_iter()
        .map(|(id, entry)| {
            let mut secret_sha256 = SecretHash::default();
            hex::decode_to_slice(&entry.secret_sha256, &mut secret_sha256).map_err(|_| {
                format!("key {id}: secret_sha256 must be the 64 hexadecimal digits of a SHA-256")
            })?;
            if !hashes.insert(secret_sha256) {
                return Err(format!("key {id}: another key has the same secret"));
            }
            let unknown = entry
                .buckets
                .iter()
                .find(|alias| !bucket_aliases.clone().any(|known| known == *alias));
            if let Some(alias) = unknown {
                return Err(format!("key {id}: bucket {alias} is not configured"));
            }
            Ok(ApiKey {
                id,
                secret_sha256,
                buckets: entry.buckets,
                key_prefixes: entry.key_prefixes,
                requests_per_second: entry.requests_per_second,
                max_waiting_uploads: entry.max_waiting_uploads,
                max_waiting_uploads_per_owner: entry.max_waiting_uploads_per_owner,
            })
        })
        .collect()
}
