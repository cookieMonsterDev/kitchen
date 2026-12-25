use std::{collections::BTreeMap, time::Duration};

use regex::Regex;
use serde::{Deserialize, Deserializer, de::Error};

use super::duration;

/// The namespace of channels without a prefix.
const DEFAULT: &str = "default";

/// Separates the namespace from the rest of the name of a channel.
const BOUNDARY: char = ':';

/// Starts the names of channels that need a token, in front of the namespace.
pub const PRIVATE_PREFIX: char = '$';

/// Comes before the users for whom a channel is.
const USER_BOUNDARY: char = '#';

const USER_SEPARATOR: char = ',';

/// The settings of the channels with one prefix. The options have the names of those in
/// Centrifugo.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Namespace {
    pub allow_subscribe_for_client: bool,
    pub allow_subscribe_for_anonymous: bool,
    pub allow_publish_for_client: bool,
    pub allow_publish_for_subscriber: bool,
    pub allow_publish_for_anonymous: bool,
    pub allow_history_for_client: bool,
    pub allow_history_for_subscriber: bool,
    pub allow_history_for_anonymous: bool,
    pub allow_presence_for_client: bool,
    pub allow_presence_for_subscriber: bool,
    pub allow_presence_for_anonymous: bool,
    pub allow_user_limited_channels: bool,
    /// What the name of a channel must look like after the prefix, when a client subscribes.
    #[serde(deserialize_with = "regex")]
    pub channel_regex: Option<Regex>,
    pub publication_data_format: DataFormat,
    pub presence: bool,
    pub join_leave: bool,
    pub force_push_join_leave: bool,
    /// Publications that are kept for each channel.
    pub history_size: usize,
    /// How long they are kept.
    #[serde(deserialize_with = "duration::deserialize")]
    pub history_ttl: Duration,
    /// How long the position of a channel is remembered after somebody last used its history.
    #[serde(deserialize_with = "duration::deserialize")]
    pub history_meta_ttl: Duration,
    pub force_positioning: bool,
    pub allow_positioning: bool,
    pub force_recovery: bool,
    pub allow_recovery: bool,
    /// The most publications that a client can miss and still recover.
    pub recovery_max_publication_limit: usize,
    /// The most publications that a client gets with one request for the history.
    pub history_max_publication_limit: usize,
    /// Whether the backend decides who may subscribe.
    pub subscribe_proxy_enabled: bool,
    /// Whether the backend decides who may publish.
    pub publish_proxy_enabled: bool,
    /// Whether the backend decides how long a subscription lasts.
    pub sub_refresh_proxy_enabled: bool,
}

impl Default for Namespace {
    fn default() -> Self {
        Self {
            allow_subscribe_for_client: false,
            allow_subscribe_for_anonymous: false,
            allow_publish_for_client: false,
            allow_publish_for_subscriber: false,
            allow_publish_for_anonymous: false,
            allow_history_for_client: false,
            allow_history_for_subscriber: false,
            allow_history_for_anonymous: false,
            allow_presence_for_client: false,
            allow_presence_for_subscriber: false,
            allow_presence_for_anonymous: false,
            allow_user_limited_channels: false,
            channel_regex: None,
            publication_data_format: DataFormat::Json,
            presence: false,
            join_leave: false,
            force_push_join_leave: false,
            history_size: 0,
            history_ttl: Duration::ZERO,
            history_meta_ttl: Duration::from_hours(720),
            force_positioning: false,
            allow_positioning: false,
            force_recovery: false,
            allow_recovery: false,
            recovery_max_publication_limit: 300,
            history_max_publication_limit: 300,
            subscribe_proxy_enabled: false,
            publish_proxy_enabled: false,
            sub_refresh_proxy_enabled: false,
        }
    }
}

impl Namespace {
    pub fn has_history(&self) -> bool {
        self.history_size > 0 && !self.history_ttl.is_zero()
    }

    pub fn who_may_subscribe(&self) -> Permission {
        Permission {
            is_for_clients: self.allow_subscribe_for_client,
            is_for_subscribers: false,
            is_for_anonymous: self.allow_subscribe_for_anonymous,
        }
    }

    pub fn who_may_publish(&self) -> Permission {
        Permission {
            is_for_clients: self.allow_publish_for_client,
            is_for_subscribers: self.allow_publish_for_subscriber,
            is_for_anonymous: self.allow_publish_for_anonymous,
        }
    }

    pub fn who_may_read_history(&self) -> Permission {
        Permission {
            is_for_clients: self.allow_history_for_client,
            is_for_subscribers: self.allow_history_for_subscriber,
            is_for_anonymous: self.allow_history_for_anonymous,
        }
    }

    pub fn who_may_read_presence(&self) -> Permission {
        Permission {
            is_for_clients: self.allow_presence_for_client,
            is_for_subscribers: self.allow_presence_for_subscriber,
            is_for_anonymous: self.allow_presence_for_anonymous,
        }
    }

    /// Whether every client could read the personal channel of somebody else.
    pub fn opens_personal_channels(&self) -> bool {
        (self.allow_subscribe_for_client && !self.allow_user_limited_channels)
            || self.allow_history_for_client
            || self.allow_presence_for_client
    }

    /// Whether publications may have data that is JSON or not. Subscribers with JSON are
    /// disconnected by what is not, so most namespaces accept none of it.
    pub fn accepts(&self, is_json: impl FnOnce() -> bool) -> bool {
        self.publication_data_format == DataFormat::Binary || is_json()
    }

    fn check(&self) -> Result<(), &'static str> {
        let has_positions = self.force_positioning
            || self.allow_positioning
            || self.force_recovery
            || self.allow_recovery;
        if (self.history_size > 0) == self.history_ttl.is_zero() {
            return Err("history_size and history_ttl need each other");
        }
        if has_positions && !self.has_history() {
            return Err("positioning and recovery need history_size and history_ttl");
        }
        if self.history_meta_ttl < self.history_ttl {
            return Err("history_meta_ttl must not be shorter than history_ttl");
        }
        Ok(())
    }
}

/// Which clients a namespace lets do something in its channels.
#[derive(Clone, Copy, Debug)]
pub struct Permission {
    is_for_clients: bool,
    /// Whether it is for clients that are subscribed to the channel.
    is_for_subscribers: bool,
    /// Whether clients without a user are not left out.
    is_for_anonymous: bool,
}

impl Permission {
    pub fn allows(self, is_anonymous: bool, is_subscribed: impl FnOnce() -> bool) -> bool {
        (self.is_for_anonymous || !is_anonymous)
            && (self.is_for_clients || (self.is_for_subscribers && is_subscribed()))
    }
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

fn regex<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Regex>, D::Error> {
    let text = String::deserialize(deserializer)?;
    let regex = Regex::new(&text)
        .map_err(|_| D::Error::custom("invalid, expected a regular expression"))?;
    Ok(Some(regex))
}

/// The configured namespaces by name.
#[derive(Clone, Debug, Default)]
pub struct Namespaces(BTreeMap<String, Namespace>);

impl Namespaces {
    /// Finds the namespace of a channel. `None` when it is not configured.
    pub fn of(&self, channel: &str) -> Option<&Namespace> {
        self.get(split(channel).0)
    }

    pub fn get(&self, name: &str) -> Option<&Namespace> {
        self.0.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Namespace)> {
        self.0.iter()
    }
}

/// The name of the namespace of a channel, and the rest of its name.
pub fn split(channel: &str) -> (&str, &str) {
    let Some((namespace, name)) = channel.split_once(BOUNDARY) else {
        return (DEFAULT, channel);
    };
    let namespace = namespace.strip_prefix(PRIVATE_PREFIX).unwrap_or(namespace);
    (namespace, name)
}

/// The channel for only this user, to which the server subscribes the clients of the user. There is
/// none for a name that would stand for several users.
pub fn personal_channel(namespace: &str, user: &str) -> Option<String> {
    let is_one_user = !user.is_empty() && !user.contains(USER_SEPARATOR);
    is_one_user.then(|| match namespace {
        DEFAULT => format!("{USER_BOUNDARY}{user}"),
        _ => format!("{namespace}{BOUNDARY}{USER_BOUNDARY}{user}"),
    })
}

/// Whether a user-limited channel is for this user. `None` when it is an ordinary one.
pub fn is_for_user(channel: &str, user: &str) -> Option<bool> {
    let (_, users) = channel.split_once(USER_BOUNDARY)?;
    Some(!user.is_empty() && users.split(USER_SEPARATOR).any(|allowed| allowed == user))
}

pub fn resolve(entries: BTreeMap<String, Namespace>) -> Result<Namespaces, String> {
    let is_valid = |name: &String| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    for (name, namespace) in &entries {
        if !is_valid(name) {
            return Err(format!(
                "namespace {name}: a name must consist of ASCII letters, digits, -, _ and ."
            ));
        }
        namespace
            .check()
            .map_err(|problem| format!("namespace {name}: {problem}"))?;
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
        assert!(namespaces.of("$chat:1").unwrap().allow_publish_for_client);
        assert!(namespaces.of("other:1").is_none());
    }

    #[test]
    fn some_channels_are_for_certain_users() {
        assert_eq!(is_for_user("news", "42"), None);
        for (channel, user, expected) in [
            ("#42", "42", true),
            ("chat:room#7,42", "42", true),
            ("chat:room#7,42", "4", false),
            ("#", "", false),
            ("#,", "", false),
        ] {
            assert_eq!(is_for_user(channel, user), Some(expected), "{channel}");
        }

        assert_eq!(personal_channel(DEFAULT, "42").as_deref(), Some("#42"));
        assert_eq!(personal_channel("me", "42").as_deref(), Some("me:#42"));
        assert_eq!(personal_channel("me", ""), None);
        // User 7 could subscribe to `#7,42` too.
        assert_eq!(personal_channel(DEFAULT, "7,42"), None);
    }

    #[test]
    fn refuses_settings_that_cannot_work() {
        for (toml, problem) in [
            ("[\"a:b\"]", "namespace a:b"),
            ("[a]\nhistory_size = 1", "need each other"),
            ("[a]\nhistory_ttl = \"1s\"", "need each other"),
            ("[a]\nforce_recovery = true", "need history_size"),
            ("[a]\nallow_positioning = true", "need history_size"),
            (
                "[a]\nhistory_size = 1\nhistory_ttl = \"2s\"\nhistory_meta_ttl = \"1s\"",
                "not be shorter",
            ),
        ] {
            let result = resolve(toml::from_str(toml).unwrap());
            assert!(result.unwrap_err().contains(problem), "{toml}");
        }
        for toml in ["[a]\nchannel_regex = \"(\"", "[a]\nhistory_ttl = \"1\""] {
            assert!(toml::from_str::<BTreeMap<String, Namespace>>(toml).is_err());
        }
    }
}
