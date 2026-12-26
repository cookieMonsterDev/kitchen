use kitchen_config::EnvReader;
use kitchen_webhooks::SigningKeys;
use url::Url;

use super::non_zero;

#[derive(Clone)]
pub struct WebhookConfig {
    pub url: Url,
    pub keys: SigningKeys,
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
    let keys = SigningKeys::parse(&secrets);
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
