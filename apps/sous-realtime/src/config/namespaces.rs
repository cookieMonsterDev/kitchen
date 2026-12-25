use std::collections::BTreeMap;

use serde::Deserialize;

/// The namespace of channels without a prefix.
const DEFAULT: &str = "default";

/// Separates the namespace from the rest of the name of a channel.
const BOUNDARY: char = ':';

/// The settings of the channels with one prefix. The options have the names of those in
/// Centrifugo.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Namespace {
    pub allow_subscribe_for_client: bool,
    pub allow_subscribe_for_anonymous: bool,
    pub allow_publish_for_client: bool,
    pub allow_publish_for_anonymous: bool,
    pub publication_data_format: DataFormat,
}

/// What the data of the publications in a namespace is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataFormat {
    #[default]
    Json,
    /// Anything. Subscribers that use JSON are disconnected by what is not JSON.
    Binary,
}

/// The configured namespaces by name.
#[derive(Clone, Debug, Default)]
pub struct Namespaces(BTreeMap<String, Namespace>);

impl Namespaces {
    /// Finds the namespace of a channel. `None` when it is not configured.
    pub fn of(&self, channel: &str) -> Option<&Namespace> {
        let name = channel
            .split_once(BOUNDARY)
            .map_or(DEFAULT, |(name, _)| name);
        self.0.get(name)
    }
}

pub fn resolve(entries: BTreeMap<String, Namespace>) -> Result<Namespaces, String> {
    let is_valid = |name: &String| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    if let Some(name) = entries.keys().find(|name| !is_valid(name)) {
        return Err(format!(
            "namespace {name}: a name must consist of ASCII letters, digits, -, _ and ."
        ));
    }
    Ok(Namespaces(entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_namespace_by_the_prefix() {
        let entries = toml::from_str("[default]\n[chat]\nallow_publish_for_client = true").unwrap();
        let namespaces = resolve(entries).unwrap();
        assert!(!namespaces.of("news").unwrap().allow_publish_for_client);
        assert!(
            namespaces
                .of("chat:room:1")
                .unwrap()
                .allow_publish_for_client
        );
        assert!(namespaces.of("other:1").is_none());
    }

    #[test]
    fn rejects_a_name_that_no_channel_can_have() {
        let entries = toml::from_str("[\"a:b\"]").unwrap();
        assert!(resolve(entries).unwrap_err().contains("namespace a:b"));
    }
}
