use std::{collections::BTreeMap, str::FromStr, time::Duration};

use regex::Regex;
use serde::{
    Deserialize, Deserializer,
    de::{
        Error,
        value::{self, StrDeserializer},
    },
};

use super::duration;

/// The namespace of channels without a prefix.
const DEFAULT: &str = "default";

/// Separates the namespace from the rest of the name of a channel.
const BOUNDARY: char = ':';

/// Comes before the users for whom a channel is.
const USER_BOUNDARY: char = '#';

const USER_SEPARATOR: char = ',';

/// The namespace of the feeds with activity.
pub const ACTIVITY: &str = "activity";

/// The settings of the channels with one prefix.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Namespace {
    pub subscribe: Access,
    pub publish: Access,
    pub read_history: Access,
    pub read_presence: Access,
    /// Whether a channel whose name ends with `#` and the IDs of users is only for these.
    pub user_limited_channels: bool,
    /// What the whole name of a channel after the prefix must look like, when a client subscribes.
    #[serde(deserialize_with = "whole_regex")]
    pub name_pattern: Option<Regex>,
    pub data_format: DataFormat,
    /// Whether the server knows who is subscribed to a channel.
    pub presence: bool,
    /// Needs the presence, because only that tells who has left together with their node.
    pub join_leave: JoinLeave,
    /// Publications that are kept for each channel.
    pub history_size: usize,
    /// How long they are kept.
    #[serde(deserialize_with = "duration::deserialize")]
    pub history_ttl: Duration,
    /// How long the position of a channel is remembered after somebody last used its history.
    #[serde(deserialize_with = "duration::deserialize")]
    pub position_ttl: Duration,
    /// Whether subscribers get what they missed, if there is a history.
    pub recovery: bool,
    /// The most publications that a client can miss and still recover.
    pub max_recovered: usize,
    /// The most publications that a client gets with one request for the history.
    pub max_history_page: usize,
    /// What subscribers can tell each other that they are doing, by the name of the kind.
    pub activity: BTreeMap<String, ActivityKind>,
    /// Whether the backend decides how long a subscription lasts. Clients do it otherwise, with
    /// new tokens.
    pub backend_renews_subscriptions: bool,
    /// Whether the backend learns when a channel gets subscribers, and when it has none any more.
    pub webhooks: bool,
    /// How long a channel can be without subscribers before the backend learns about it.
    #[serde(deserialize_with = "duration::deserialize")]
    pub empty_delay: Duration,
}

impl Default for Namespace {
    fn default() -> Self {
        Self {
            subscribe: Access::Nobody,
            publish: Access::Nobody,
            read_history: Access::Nobody,
            read_presence: Access::Nobody,
            user_limited_channels: false,
            name_pattern: None,
            data_format: DataFormat::Json,
            presence: false,
            join_leave: JoinLeave::Never,
            history_size: 0,
            history_ttl: Duration::ZERO,
            position_ttl: Duration::from_hours(720),
            recovery: true,
            max_recovered: 300,
            max_history_page: 300,
            activity: BTreeMap::new(),
            backend_renews_subscriptions: false,
            webhooks: false,
            empty_delay: Duration::from_secs(10),
        }
    }
}

/// Something that subscribers can be doing in a channel.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActivityKind {
    /// Which subscribers may do it.
    pub set: Access,
    /// How long it lasts when the client does not renew it.
    #[serde(deserialize_with = "duration::deserialize")]
    pub lifetime: Duration,
    /// Time between two updates of one connection.
    #[serde(deserialize_with = "duration::deserialize")]
    pub min_interval: Duration,
    /// The largest data of an update.
    pub max_data_bytes: usize,
    /// Of how many a message says who they are. It always has the number of all.
    pub max_listed: usize,
}

impl Default for ActivityKind {
    fn default() -> Self {
        Self {
            set: Access::Subscribers,
            lifetime: Duration::from_secs(10),
            min_interval: Duration::from_millis(100),
            max_data_bytes: 1024,
            max_listed: 10,
        }
    }
}

impl ActivityKind {
    fn check(&self) -> Result<(), &'static str> {
        if matches!(self.set, Access::Everyone | Access::Backend) {
            return Err("set must be \"nobody\", \"subscribers\" or \"users\"");
        }
        if self.lifetime <= self.min_interval {
            return Err("lifetime must be longer than min_interval");
        }
        Ok(())
    }
}

/// Which clients may do something in the channels of a namespace. A token and the server API can
/// always allow more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    #[default]
    Nobody,
    /// Clients that are subscribed to the channel.
    Subscribers,
    /// Clients that have a user.
    Users,
    Everyone,
    /// The backend is asked each time.
    Backend,
}

impl FromStr for Access {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        // The error of Serde would quote the text. This is for actions that need no subscription.
        Self::deserialize(StrDeserializer::<value::Error>::new(text))
            .map_err(|_| "expected nobody, users, everyone or backend")
    }
}

impl Access {
    pub fn allows(self, has_user: bool, is_subscribed: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Nobody | Self::Backend => false,
            Self::Subscribers => is_subscribed(),
            Self::Users => has_user,
            Self::Everyone => true,
        }
    }

    /// Whether clients that have nothing to do with a channel are allowed.
    fn is_open(self) -> bool {
        matches!(self, Self::Users | Self::Everyone)
    }
}

/// Which subscribers learn that others join and leave a channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinLeave {
    #[default]
    Never,
    /// Those that ask for it when they subscribe.
    Requested,
    Always,
}

impl Namespace {
    pub fn has_history(&self) -> bool {
        self.history_size > 0 && !self.history_ttl.is_zero()
    }

    /// Whether every client could use the personal channel of somebody else.
    pub fn opens_personal_channels(&self) -> bool {
        (self.subscribe.is_open() && !self.user_limited_channels)
            || self.publish.is_open()
            || self.read_history.is_open()
            || self.read_presence.is_open()
    }

    /// Whether publications may have data that is JSON or not. Subscribers with JSON are
    /// disconnected by what is not, so most namespaces accept none of it.
    pub fn accepts(&self, is_json: impl FnOnce() -> bool) -> bool {
        self.data_format == DataFormat::Binary || is_json()
    }

    fn check(&self) -> Result<(), &'static str> {
        if self.subscribe == Access::Subscribers {
            return Err("subscribe cannot be \"subscribers\", because nobody could become one");
        }
        if [self.read_history, self.read_presence].contains(&Access::Backend) {
            return Err("read_history and read_presence cannot be \"backend\"");
        }
        if (self.history_size > 0) == self.history_ttl.is_zero() {
            return Err("history_size and history_ttl need each other");
        }
        if self.read_history != Access::Nobody && !self.has_history() {
            return Err("read_history needs history_size and history_ttl");
        }
        if self.read_presence != Access::Nobody && !self.presence {
            return Err("read_presence needs presence");
        }
        if self.join_leave != JoinLeave::Never && !self.presence {
            return Err("join_leave needs presence");
        }
        if self.position_ttl < self.history_ttl {
            return Err("position_ttl must not be shorter than history_ttl");
        }
        Ok(())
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

/// Reads a regular expression that matches only a whole text.
fn whole_regex<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Regex>, D::Error> {
    let text = String::deserialize(deserializer)?;
    // Alone first, because the group would make something else of `a)|(b`, which is not valid.
    let regex = Regex::new(&text)
        .and_then(|_| Regex::new(&format!("^(?:{text})$")))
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

    pub fn have_activity(&self) -> bool {
        self.0
            .values()
            .any(|namespace| !namespace.activity.is_empty())
    }
}

/// The name of the namespace of a channel, and the rest of its name.
pub fn split(channel: &str) -> (&str, &str) {
    let Some((namespace, name)) = channel.split_once(BOUNDARY) else {
        return (DEFAULT, channel);
    };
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
        for (kind, settings) in &namespace.activity {
            settings
                .check()
                .map_err(|problem| format!("namespace {name}: activity {kind}: {problem}"))?;
        }
    }
    let namespaces = Namespaces(entries);
    if namespaces.have_activity() && namespaces.get(ACTIVITY).is_some() {
        return Err(format!(
            "namespace {ACTIVITY}: the name belongs to the feeds of the namespaces with activity"
        ));
    }
    Ok(namespaces)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_namespace_by_the_prefix() {
        let entries = toml::from_str("[default]\n[chat]\npublish = \"users\"").unwrap();
        let namespaces = resolve(entries).unwrap();
        let publish = |channel| Some(namespaces.of(channel)?.publish);
        assert_eq!(publish("news"), Some(Access::Nobody));
        assert_eq!(publish("chat:room:1"), Some(Access::Users));
        assert_eq!(publish("other:1"), None);
    }

    #[test]
    fn access_depends_on_the_client() {
        for (access, expected) in [
            (Access::Nobody, [false, false, false]),
            (Access::Subscribers, [false, true, false]),
            (Access::Users, [false, false, true]),
            (Access::Everyone, [true, true, true]),
            (Access::Backend, [false, false, false]),
        ] {
            let clients = [(false, false), (false, true), (true, false)];
            let allowed =
                clients.map(|(has_user, is_subscribed)| access.allows(has_user, || is_subscribed));
            assert_eq!(allowed, expected, "{access:?}");
        }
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
    fn a_pattern_matches_the_whole_name() {
        for (pattern, name, expected) in [
            ("[0-9]+", "12", true),
            ("[0-9]+", "admin-1", false),
            ("[0-9]+", "1\n", false),
            ("a|b", "b", true),
            ("a|b", "ax", false),
            ("a|b", "xb", false),
            ("a|ab", "ab", true),
            ("^[0-9]+$", "12", true),
        ] {
            let toml = format!("name_pattern = '{pattern}'");
            let namespace: Namespace = toml::from_str(&toml).unwrap();
            let is_match = namespace.name_pattern.unwrap().is_match(name);
            assert_eq!(is_match, expected, "{pattern} {name:?}");
        }
    }

    #[test]
    fn refuses_settings_that_cannot_work() {
        for (toml, problem) in [
            ("[\"a:b\"]", "namespace a:b"),
            ("[a]\nhistory_size = 1", "need each other"),
            ("[a]\nhistory_ttl = \"1s\"", "need each other"),
            ("[a]\nsubscribe = \"subscribers\"", "nobody could"),
            ("[a]\nread_history = \"backend\"", "cannot be"),
            ("[a]\nread_history = \"everyone\"", "needs history_size"),
            (
                "[a]\nread_presence = \"everyone\"",
                "read_presence needs presence",
            ),
            (
                "[a]\njoin_leave = \"requested\"",
                "a: join_leave needs presence",
            ),
            (
                "[a]\njoin_leave = \"always\"",
                "a: join_leave needs presence",
            ),
            (
                "[a]\nhistory_size = 1\nhistory_ttl = \"2s\"\nposition_ttl = \"1s\"",
                "not be shorter",
            ),
            (
                "[a.activity.x]\nset = \"everyone\"",
                "a: activity x: set must",
            ),
            ("[a.activity.x]\nlifetime = \"100ms\"", "must be longer"),
            ("[activity]\n[a.activity.x]", "namespace activity"),
        ] {
            let result = resolve(toml::from_str(toml).unwrap());
            assert!(result.unwrap_err().contains(problem), "{toml}");
        }
        for toml in [
            "[a]\nname_pattern = \"(\"",
            "[a]\nname_pattern = \"a)|(b\"",
            "[a]\nhistory_ttl = \"1\"",
        ] {
            assert!(toml::from_str::<BTreeMap<String, Namespace>>(toml).is_err());
        }
    }
}
