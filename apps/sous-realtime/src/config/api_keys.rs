use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use serde::Deserialize;

use super::{
    env::EnvReader,
    namespaces::{self, Namespaces},
    resolved,
};

/// The SHA-256 of the secret of a key of the server API.
pub type SecretHash = [u8; 32];

pub type ApiKeys = BTreeMap<SecretHash, Arc<ApiKey>>;

/// What the backend may do with one key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApiKey {
    /// `None` allows all.
    methods: Option<BTreeSet<ApiMethod>>,
    /// `None` allows all.
    namespaces: Option<BTreeSet<String>>,
}

impl ApiKey {
    pub fn allows_method(&self, method: ApiMethod) -> bool {
        let methods = self.methods.as_ref();
        methods.is_none_or(|methods| methods.contains(&method))
    }

    pub fn allows_channel(&self, channel: &str) -> bool {
        let namespaces = self.namespaces.as_ref();
        namespaces.is_none_or(|names| names.contains(namespaces::split(channel).0))
    }

    /// Whether it may do what does not concern a single channel.
    pub fn allows_every_namespace(&self) -> bool {
        self.namespaces.is_none()
    }
}

/// A method of the server API that a key can be limited to. `batch` is not one, because each of its
/// commands needs the permission for its own method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ApiMethod {
    Publish,
    Broadcast,
    Subscribe,
    Unsubscribe,
    Disconnect,
    Refresh,
    Presence,
    PresenceStats,
    History,
    HistoryRemove,
    Channels,
    Info,
    Status,
    StatusUpdate,
}

impl ApiMethod {
    pub const ALL: [Self; 14] = [
        Self::Publish,
        Self::Broadcast,
        Self::Subscribe,
        Self::Unsubscribe,
        Self::Disconnect,
        Self::Refresh,
        Self::Presence,
        Self::PresenceStats,
        Self::History,
        Self::HistoryRemove,
        Self::Channels,
        Self::Info,
        Self::Status,
        Self::StatusUpdate,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Broadcast => "broadcast",
            Self::Subscribe => "subscribe",
            Self::Unsubscribe => "unsubscribe",
            Self::Disconnect => "disconnect",
            Self::Refresh => "refresh",
            Self::Presence => "presence",
            Self::PresenceStats => "presence_stats",
            Self::History => "history",
            Self::HistoryRemove => "history_remove",
            Self::Channels => "channels",
            Self::Info => "info",
            Self::Status => "status",
            Self::StatusUpdate => "status_update",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiKeyEntry {
    secret_sha256: String,
    methods: Option<Vec<String>>,
    namespaces: Option<BTreeSet<String>>,
}

pub fn read(env: &mut EnvReader, namespaces: &Namespaces) -> ApiKeys {
    env.optional_toml("API_KEYS")
        .and_then(|entries| resolved(env, "API_KEYS", resolve(entries, namespaces)))
        .unwrap_or_default()
}

fn resolve(
    entries: BTreeMap<String, ApiKeyEntry>,
    configured: &Namespaces,
) -> Result<ApiKeys, String> {
    let mut keys = ApiKeys::new();
    for (id, entry) in entries {
        let mut hash = SecretHash::default();
        hex::decode_to_slice(&entry.secret_sha256, &mut hash).map_err(|_| {
            format!("key {id}: secret_sha256 must be the 64 hexadecimal digits of a SHA-256")
        })?;
        let methods = entry
            .methods
            .map(|names| names.iter().map(|name| method(name)).collect())
            .transpose()
            .map_err(|problem| format!("key {id}: {problem}"))?;
        let mut names = entry.namespaces.iter().flatten();
        if !names.all(|name| configured.get(name).is_some()) {
            return Err(format!(
                "key {id}: namespaces must contain only names of configured namespaces"
            ));
        }
        let key = ApiKey {
            methods,
            namespaces: entry.namespaces,
        };
        if keys.insert(hash, Arc::new(key)).is_some() {
            return Err(format!("key {id}: another key has the same secret"));
        }
    }
    Ok(keys)
}

fn method(name: &str) -> Result<ApiMethod, String> {
    let method = ApiMethod::ALL
        .into_iter()
        .find(|method| method.name() == name);
    method.ok_or_else(|| {
        let names = ApiMethod::ALL.map(ApiMethod::name).join(", ");
        format!("methods must contain only {names}")
    })
}

/// Keys from TOML, for the namespaces.
#[cfg(test)]
pub fn api_keys(toml: &str, namespaces: &Namespaces) -> Result<ApiKeys, String> {
    resolve(toml::from_str(toml).unwrap(), namespaces)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    fn load(limits: &str) -> Result<ApiKey, String> {
        let namespaces = crate::config::namespaces("[default]\n[chat]");
        let toml = format!("[web]\nsecret_sha256 = '{HASH}'\n{limits}");
        let keys = api_keys(&toml, &namespaces)?;
        Ok(ApiKey::clone(keys.values().next().unwrap()))
    }

    #[test]
    fn a_key_without_limits_allows_everything() {
        let key = load("").unwrap();
        assert!(ApiMethod::ALL.iter().all(|m| key.allows_method(*m)));
        assert!(key.allows_channel("news") && key.allows_channel("chat:1"));
        assert!(key.allows_every_namespace());
    }

    #[test]
    fn a_key_allows_only_what_is_listed() {
        let key = load("methods = ['publish', 'history_remove']").unwrap();
        let allowed = ApiMethod::ALL.into_iter().filter(|m| key.allows_method(*m));
        let expected = [ApiMethod::Publish, ApiMethod::HistoryRemove];
        assert_eq!(allowed.collect::<Vec<_>>(), expected);
        assert!(key.allows_every_namespace());

        let key = load("namespaces = ['chat']").unwrap();
        assert!(key.allows_channel("chat:1:2"));
        for channel in ["news", "chat", "", ":", "chatter:1", "other:chat:1"] {
            assert!(!key.allows_channel(channel), "{channel}");
        }
        assert!(!key.allows_every_namespace());
        assert!(
            load("namespaces = ['default']")
                .unwrap()
                .allows_channel("a")
        );

        let key = load("methods = []\nnamespaces = []").unwrap();
        assert!(!key.allows_method(ApiMethod::Info) && !key.allows_channel("a"));
    }

    #[test]
    fn refuses_limits_that_name_nothing() {
        for (limits, problem) in [
            ("methods = ['hunter2']", "only publish, broadcast, "),
            ("methods = ['batch']", "only publish, broadcast, "),
            ("methods = ['Publish']", "only publish, broadcast, "),
            ("namespaces = ['chat', 'hunter2']", "configured namespaces"),
        ] {
            let message = load(limits).unwrap_err();
            assert!(message.starts_with("key web: "), "{message}");
            assert!(message.contains(problem), "{message}");
            assert!(!message.contains("hunter2"), "{message}");
        }
    }

    #[test]
    fn refuses_secrets_that_cannot_work() {
        let namespaces = Namespaces::default();
        let twice = format!("[a]\nsecret_sha256 = '{HASH}'\n[b]\nsecret_sha256 = '{HASH}'");
        let problem = api_keys(&twice, &namespaces).unwrap_err();
        assert_eq!(problem, "key b: another key has the same secret");
        let problem = api_keys("[a]\nsecret_sha256 = '01'", &namespaces).unwrap_err();
        assert!(problem.contains("64 hexadecimal digits"), "{problem}");
    }
}
