use std::sync::Arc;

use kitchen_config::Secret;
use kitchen_webhooks::SigningKeys;
use reqwest::Url;
use serde::Deserialize;

use super::{network::read_url, tables::Table};
use crate::{
    transport::AddressPolicy,
    webhooks::{EventFilter, EventKind},
};

/// Where events are sent, and what signs them.
#[derive(Clone)]
pub struct WebhookConfig {
    pub name: Arc<str>,
    pub url: Url,
    pub keys: SigningKeys,
    pub events: EventFilter,
}

/// A table of `SOUS_PUSH_WEBHOOKS`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookEntry {
    url: String,
    /// Optional only here, because the error of [`Secret`] would not name the field.
    secrets: Option<Secret>,
    events: Option<Vec<String>>,
}

pub fn resolve(
    table: &mut Table<'_>,
    entry: WebhookEntry,
    addresses: &AddressPolicy,
) -> Option<WebhookConfig> {
    let url = table.check(read_url("url", &entry.url, addresses));
    let secrets = entry.secrets.as_ref().map(Secret::expose);
    let keys = secrets.and_then(SigningKeys::parse).ok_or_else(|| {
        "secrets must be whsec_ followed by 24 to 64 bytes in base64, several with spaces between \
         them"
            .to_owned()
    });
    let keys = table.check(keys);
    let events = table.check(
        entry
            .events
            .as_deref()
            .map_or_else(|| Ok(EventFilter::default()), event_filter),
    );
    Some(WebhookConfig {
        name: table.name.into(),
        url: url?,
        keys: keys?,
        events: events?,
    })
}

fn event_filter(names: &[String]) -> Result<EventFilter, String> {
    let filter = EventFilter::parse(names.iter().map(String::as_str)).ok();
    filter.filter(|_| !names.is_empty()).ok_or_else(|| {
        let kinds: Vec<_> = EventKind::ALL.iter().map(|kind| kind.name()).collect();
        format!(
            "events must list some of {}, or patterns such as message.*",
            kinds.join(", ")
        )
    })
}
