//! Process configuration, read once at startup from environment variables.

mod api_keys;
mod backend;
mod duration;
mod env;
mod limits;
mod namespaces;
mod origins;
mod redis;
mod status;
mod telemetry;
mod tokens;
mod webhook;

use std::{
    net::{Ipv4Addr, SocketAddr},
    num::{NonZeroU32, NonZeroUsize},
    thread::available_parallelism,
    time::Duration,
};

use rustix::system::uname;
use tracing_subscriber::EnvFilter;

use env::EnvReader;

#[cfg(test)]
pub use api_keys::api_keys;
pub use api_keys::{ApiKey, ApiKeys, ApiMethod, SecretHash};
pub use backend::{BackendSettings, EndpointSettings};
pub use env::safe_hint;
pub use limits::Limits;
pub use namespaces::{
    ACTIVITY, Access, ActivityKind, JoinLeave, Namespace, Namespaces, is_for_user,
    personal_channel, split,
};
pub use origins::AllowedOrigins;
pub use redis::RedisSettings;
pub use status::{OFFLINE, StatusSettings};
pub use telemetry::TelemetryConfig;
pub use tokens::{KeySource, TokenRules, TokenSettings};
pub use webhook::WebhookSettings;

/// More threads than a computer has cores bring nothing, and each takes memory.
const MAX_WORKERS: usize = 1024;

pub struct Config {
    pub listen_addr: SocketAddr,
    /// Threads that serve connections.
    pub workers: NonZeroUsize,
    pub node: NodeConfig,
    pub api_keys: ApiKeys,
    pub webhook: Option<WebhookSettings>,
    pub tokens: TokenSettings,
    pub backend: BackendSettings,
    pub log_filter: EnvFilter,
    /// Set when telemetry is exported.
    pub telemetry: Option<TelemetryConfig>,
    /// Variables with the app's prefix that no setting uses, reported once logging works.
    pub unknown_variables: Vec<String>,
}

/// What a node needs as long as it runs.
pub struct NodeConfig {
    /// What the server API calls this node, next to an ID that no other node has.
    pub name: String,
    pub namespaces: Namespaces,
    /// Whether clients may connect without a token.
    pub allow_anonymous: bool,
    pub allowed_origins: AllowedOrigins,
    /// The namespace of the channels that each user has for themselves, if there are any.
    pub personal_namespace: Option<String>,
    pub statuses: StatusSettings,
    /// How the node reaches what it shares with others, if there are others.
    pub redis: Option<RedisSettings>,
    pub timeouts: Timeouts,
    pub limits: Limits,
}

/// How long the server waits for a client.
#[derive(Clone, Debug)]
pub struct Timeouts {
    /// Time to send `connect`.
    pub connect: Duration,
    pub ping_interval: Duration,
    /// Time to answer a ping.
    pub pong: Duration,
    /// Time for all clients to leave when the server stops.
    pub shutdown: Duration,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid configuration:\n  - {}", .0.join("\n  - "))]
pub struct ConfigError(Vec<String>);

/// Reads only the listen address, for the health probe of a running node.
pub fn listen_addr_from_env() -> Result<SocketAddr, ConfigError> {
    let mut env = EnvReader::new(std::env::vars_os());
    let address = listen_addr(&mut env);
    match env.finish() {
        (problems, _) if problems.is_empty() => Ok(address),
        (problems, _) => Err(ConfigError(problems)),
    }
}

fn listen_addr(env: &mut EnvReader) -> SocketAddr {
    env.parsed(
        "LISTEN_ADDR",
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
    )
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::read(EnvReader::new(std::env::vars_os()))
    }

    fn read(mut env: EnvReader) -> Result<Self, ConfigError> {
        let listen_addr = listen_addr(&mut env);
        let name = env
            .optional("NODE_NAME")
            .unwrap_or_else(|| uname().nodename().to_string_lossy().into_owned());
        let workers = env.parsed(
            "WORKERS",
            available_parallelism().unwrap_or(NonZeroUsize::MIN),
        );
        if workers.get() > MAX_WORKERS {
            env.problem("WORKERS", format!("must be at most {MAX_WORKERS}"));
        }
        let namespaces = env
            .optional_toml("NAMESPACES")
            .and_then(|entries| resolved(&mut env, "NAMESPACES", namespaces::resolve(entries)))
            .unwrap_or_default();
        let api_keys = api_keys::read(&mut env, &namespaces);
        let allow_anonymous = env.parsed("ALLOW_ANONYMOUS", false);
        let allowed_origins = origins::read(&mut env);
        let personal_namespace = env.optional("PERSONAL_CHANNEL_NAMESPACE");
        if let Some(name) = &personal_namespace {
            match namespaces.get(name) {
                None => env.problem(
                    "PERSONAL_CHANNEL_NAMESPACE",
                    "must be the name of a namespace",
                ),
                Some(namespace) if namespace.opens_personal_channels() => env.problem(
                    "PERSONAL_CHANNEL_NAMESPACE",
                    "names a namespace that lets clients use the channels of others. There, \
                     publish, read_history and read_presence can be \"subscribers\", and subscribe \
                     needs user_limited_channels",
                ),
                Some(_) => {}
            }
        }
        let statuses = StatusSettings::read(&mut env);
        let redis = redis::read(&mut env);
        let webhook = webhook::read(&mut env, &namespaces, &statuses);
        let tokens = tokens::read(&mut env);
        let backend: BackendSettings = env.optional_toml("BACKEND").unwrap_or_default();
        if let Err(problem) = backend.check(&namespaces, &statuses) {
            env.problem("BACKEND", problem);
        }
        let limits = Limits::read(&mut env);
        let log_filter = env.parsed("LOG", EnvFilter::new("info"));
        let telemetry = telemetry::read(&mut env);
        let timeouts = timeouts(&mut env);

        let (problems, unknown_variables) = env.finish();
        if !problems.is_empty() {
            return Err(ConfigError(problems));
        }
        Ok(Self {
            listen_addr,
            workers,
            node: NodeConfig {
                name,
                namespaces,
                allow_anonymous,
                allowed_origins,
                personal_namespace,
                statuses,
                redis,
                timeouts,
                limits,
            },
            api_keys,
            webhook,
            tokens,
            backend,
            log_filter,
            telemetry,
            unknown_variables,
        })
    }
}

fn timeouts(env: &mut EnvReader) -> Timeouts {
    let timeouts = Timeouts {
        connect: seconds(env, "CONNECT_TIMEOUT_SECONDS", 10),
        ping_interval: seconds(env, "PING_INTERVAL_SECONDS", 25),
        pong: seconds(env, "PONG_TIMEOUT_SECONDS", 8),
        shutdown: seconds(env, "SHUTDOWN_TIMEOUT_SECONDS", 30),
    };
    if timeouts.pong >= timeouts.ping_interval {
        env.problem(
            "PONG_TIMEOUT_SECONDS",
            "must be shorter than the time between two pings",
        );
    }
    timeouts
}

fn seconds(env: &mut EnvReader, name: &str, default: u32) -> Duration {
    let default = NonZeroU32::new(default).expect("a default is not zero");
    Duration::from_secs(env.parsed(name, default).get().into())
}

fn resolved<T>(env: &mut EnvReader, name: &str, result: Result<T, String>) -> Option<T> {
    result.map_err(|problem| env.problem(name, problem)).ok()
}

/// Namespaces from TOML.
#[cfg(test)]
pub fn namespaces(toml: &str) -> Namespaces {
    namespaces::resolve(toml::from_str(toml).unwrap()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(variables: &[(&str, &str)]) -> Result<Config, ConfigError> {
        Config::read(EnvReader::of(variables))
    }

    #[test]
    fn applies_defaults() {
        let config = load(&[]).unwrap();
        assert_eq!(config.listen_addr.port(), 8080);
        assert!(!config.node.name.is_empty());
        assert!(!config.node.allow_anonymous);
        assert!(config.api_keys.is_empty());
        assert_eq!(config.node.limits.api_request_bytes.get(), 32 * 1024 * 1024);
        assert!(config.node.namespaces.of("news").is_none());
    }

    #[test]
    fn lists_all_problems_at_once_without_values() {
        let changes = [
            ("WORKERS", "1025"),
            ("PONG_TIMEOUT_SECONDS", "25"),
            ("ALLOW_ANONYMOUS", "hunter2"),
            ("LOG", "sous_realtime=loud"),
            ("API_KEYS", "[web]\nsecret_sha256 = \"hunter2\""),
            ("MAX_API_REQUEST_BYTES", "0"),
            ("NAMESPACES", "[chat]\nhunter2"),
            ("BACKEND", "[rpc]\nurl = \"hunter2\""),
        ];
        let message = load(&changes).err().unwrap().to_string();
        for (name, _) in changes {
            let name = format!("SOUS_REALTIME_{name} ");
            assert!(message.contains(&name), "{message}");
        }
        assert!(!message.contains("hunter2"), "{message}");
    }

    #[test]
    fn personal_channels_are_closed_to_others() {
        for (toml, problem) in [
            ("[chat]", Some("must be the name")),
            ("[me]", None),
            (
                "[me]\nsubscribe = \"users\"",
                Some("needs user_limited_channels"),
            ),
            (
                "[me]\npublish = \"users\"\nuser_limited_channels = true",
                Some("can be \"subscribers\""),
            ),
            (
                "[me]\npresence = true\nread_presence = \"everyone\"",
                Some("can be \"subscribers\""),
            ),
            (
                "[me]\nsubscribe = \"users\"\nuser_limited_channels = true\npublish = \"subscribers\"",
                None,
            ),
        ] {
            let personal = ("PERSONAL_CHANNEL_NAMESPACE", "me");
            let result = load(&[("NAMESPACES", toml), personal]);
            let message = result.err().map(|error| error.to_string());
            assert_eq!(message.is_some(), problem.is_some(), "{toml}: {message:?}");
            let expected = problem.unwrap_or_default();
            assert!(message.unwrap_or_default().contains(expected), "{toml}");
        }
    }

    #[test]
    fn a_namespace_needs_the_endpoints_that_it_asks() {
        let namespaces = ("NAMESPACES", "[chat]\nsubscribe = \"backend\"");
        let message = load(&[namespaces]).err().unwrap().to_string();
        assert!(
            message.contains("SOUS_REALTIME_BACKEND has no endpoint for subscribe"),
            "{message}"
        );
        let backend = ("BACKEND", "[subscribe]\nurl = \"http://app.example\"");
        assert!(load(&[namespaces, backend]).is_ok());
    }
}
