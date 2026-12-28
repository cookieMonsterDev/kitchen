use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use kitchen_config::{SecretHash, parse_hash};
use serde::Deserialize;

use super::{PREFIX, webhook::Webhook};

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
    /// The name of the webhook that gets its events. `None` stands for the default one.
    pub webhook: Option<String>,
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
    pub webhook: Option<String>,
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

/// Checks the keys against the configured bucket aliases and the names of the webhooks.
pub fn resolve<'a>(
    entries: BTreeMap<String, ApiKeyEntry>,
    bucket_aliases: impl Iterator<Item = &'a String> + Clone,
    webhooks: &BTreeMap<String, Webhook>,
) -> Result<Vec<ApiKey>, String> {
    if entries.is_empty() {
        return Err("needs at least one API key".to_owned());
    }
    let mut hashes = BTreeSet::new();
    entries
        .into_iter()
        .map(|(id, entry)| {
            let secret_sha256 = parse_hash("secret_sha256", &entry.secret_sha256)
                .map_err(|problem| format!("key {id}: {problem}"))?;
            if !hashes.insert(secret_sha256) {
                return Err(format!("key {id}: another key has the same secret"));
            }
            let is_configured = |alias| bucket_aliases.clone().any(|known| known == alias);
            if !entry.buckets.iter().all(is_configured) {
                let aliases: Vec<_> = bucket_aliases.clone().map(String::as_str).collect();
                let aliases = aliases.join(", ");
                return Err(format!("key {id}: buckets may only contain {aliases}"));
            }
            if let Some(webhook) = &entry.webhook
                && !webhooks.contains_key(webhook)
            {
                let names: Vec<_> = webhooks.keys().map(String::as_str).collect();
                let expected = if names.is_empty() {
                    format!("needs a table in {PREFIX}WEBHOOKS")
                } else {
                    format!("may only be {}", names.join(", "))
                };
                return Err(format!("key {id}: webhook {expected}"));
            }
            Ok(ApiKey {
                id,
                secret_sha256,
                buckets: entry.buckets,
                key_prefixes: entry.key_prefixes,
                requests_per_second: entry.requests_per_second,
                max_waiting_uploads: entry.max_waiting_uploads,
                max_waiting_uploads_per_owner: entry.max_waiting_uploads_per_owner,
                webhook: entry.webhook,
            })
        })
        .collect()
}
