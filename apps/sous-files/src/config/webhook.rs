use base64::{Engine, prelude::BASE64_STANDARD};
use kitchen_config::EnvReader;
use url::Url;

use super::non_zero;

/// Standard Webhooks asks for keys of 24 to 64 bytes.
const KEY_BYTES: std::ops::RangeInclusive<usize> = 24..=64;

#[derive(Clone)]
pub struct WebhookConfig {
    pub url: Url,
    /// Signing keys. The first is current; the others are still accepted by receivers
    /// that have not switched yet.
    pub keys: Vec<Vec<u8>>,
    pub max_concurrent_deliveries: u32,
}

/// Returns `None` after recording a problem.
pub fn read(env: &mut EnvReader) -> Option<WebhookConfig> {
    let url = env.required("WEBHOOK_URL");
    let secrets = env.required("WEBHOOK_SECRETS");
    let max_concurrent_deliveries = env.parsed("MAX_CONCURRENT_DELIVERIES", non_zero(128)).get();
    if url.is_empty() || secrets.is_empty() {
        return None;
    }
    let url = Url::parse(&url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
    if url.is_none() {
        env.problem("WEBHOOK_URL", "must be an http or https URL");
    }
    let keys: Option<Vec<_>> = secrets.split_whitespace().map(decode_key).collect();
    if keys.is_none() {
        env.problem(
            "WEBHOOK_SECRETS",
            "must be whsec_ followed by 24 to 64 bytes in base64, separated by spaces",
        );
    }
    Some(WebhookConfig {
        url: url?,
        keys: keys?,
        max_concurrent_deliveries,
    })
}

fn decode_key(secret: &str) -> Option<Vec<u8>> {
    let key = BASE64_STANDARD
        .decode(secret.strip_prefix("whsec_")?)
        .ok()?;
    KEY_BYTES.contains(&key.len()).then_some(key)
}
