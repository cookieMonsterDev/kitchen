use std::collections::{BTreeMap, BTreeSet};

use kitchen_config::{EnvReader, Secret};
use kitchen_webhooks::SigningKeys;
use serde::Deserialize;
use url::Url;

use super::{ApiKey, PREFIX, non_zero};
use crate::model::DeliveryScope;

const URL_PROBLEM: &str = "must be an http or https URL";

/// A webhook that gets the events of its scope.
#[derive(Clone)]
pub struct WebhookConfig {
    /// `None` for the default webhook.
    pub name: Option<String>,
    pub scope: DeliveryScope,
    pub url: Url,
    pub keys: SigningKeys,
    pub max_concurrent_deliveries: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebhookEntry {
    url: String,
    secrets: Vec<Secret>,
}

/// Where events are sent, and what signs them.
pub struct Webhook {
    url: Url,
    keys: SigningKeys,
}

/// The webhooks that API keys can name. Returns `None` after recording a problem with one of them.
pub fn read_named(env: &mut EnvReader) -> Option<BTreeMap<String, Webhook>> {
    let entries = env.toml_or_default("WEBHOOKS")?;
    env.resolved("WEBHOOKS", resolve(entries))
}

fn resolve(entries: BTreeMap<String, WebhookEntry>) -> Result<BTreeMap<String, Webhook>, String> {
    entries
        .into_iter()
        .map(|(name, entry)| {
            let url = parse_url(&entry.url)
                .ok_or_else(|| format!("webhook {name}: url {URL_PROBLEM}"))?;
            let secrets: Vec<_> = entry.secrets.iter().map(Secret::expose).collect();
            let keys = SigningKeys::parse(&secrets.join(" ")).ok_or_else(|| {
                format!(
                    "webhook {name}: secrets must list at least one, each whsec_ followed by \
                     24 to 64 bytes in base64"
                )
            })?;
            Ok((name, Webhook { url, keys }))
        })
        .collect()
}

/// The webhooks that API keys use, each with the events of its API keys. When a problem was recorded,
/// some can be missing.
pub fn read(
    env: &mut EnvReader,
    named: BTreeMap<String, Webhook>,
    api_keys: &[ApiKey],
    needs_default: bool,
) -> Vec<WebhookConfig> {
    let default = read_default(env, needs_default).map(|webhook| (None, webhook));
    let max_concurrent_deliveries = env.parsed("MAX_CONCURRENT_DELIVERIES", non_zero(128)).get();
    let has_named = !named.is_empty();
    let named = named
        .into_iter()
        .map(|(name, webhook)| (Some(name), webhook));
    default
        .into_iter()
        .chain(named)
        .filter_map(|(name, Webhook { url, keys })| {
            let users = api_keys.iter().filter(|api_key| api_key.webhook == name);
            let ids: BTreeSet<_> = users.map(|api_key| api_key.id.clone()).collect();
            let is_used = !ids.is_empty();
            is_used.then_some(WebhookConfig {
                name,
                // Nobody knows which of several webhooks got the events of a removed API key.
                scope: if has_named {
                    DeliveryScope::ApiKeys(ids)
                } else {
                    DeliveryScope::All
                },
                url,
                keys,
                max_concurrent_deliveries,
            })
        })
        .collect()
}

/// The webhook of the API keys that name none. Returns `None` when it is not set, or after recording a
/// problem.
fn read_default(env: &mut EnvReader, is_required: bool) -> Option<Webhook> {
    const URL: &str = "WEBHOOK_URL";
    const SECRETS: &str = "WEBHOOK_SECRETS";
    let [url, secrets] = [URL, SECRETS].map(|name| {
        if is_required {
            env.required(name)
        } else {
            env.optional(name).unwrap_or_default()
        }
    });
    if url.is_empty() || secrets.is_empty() {
        if !is_required && url.is_empty() != secrets.is_empty() {
            let (missing, set) = if url.is_empty() {
                (URL, SECRETS)
            } else {
                (SECRETS, URL)
            };
            env.problem(missing, format!("is required with {PREFIX}{set}"));
        }
        return None;
    }
    let url = parse_url(&url);
    if url.is_none() {
        env.problem(URL, URL_PROBLEM);
    }
    let keys = SigningKeys::parse(&secrets);
    if keys.is_none() {
        env.problem(
            SECRETS,
            "must be whsec_ followed by 24 to 64 bytes in base64, separated by spaces",
        );
    }
    Some(Webhook {
        url: url?,
        keys: keys?,
    })
}

fn parse_url(text: &str) -> Option<Url> {
    Url::parse(text)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}
