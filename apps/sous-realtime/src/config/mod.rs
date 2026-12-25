//! Process configuration, read once at startup from environment variables.

mod api_keys;
mod env;
mod namespaces;

use std::{
    collections::BTreeSet,
    ffi::OsString,
    net::{Ipv4Addr, SocketAddr},
    num::{NonZeroU32, NonZeroUsize},
    thread::available_parallelism,
    time::Duration,
};

use tracing_subscriber::EnvFilter;

use env::EnvReader;

pub use api_keys::SecretHash;
pub use namespaces::{DataFormat, Namespace, Namespaces};

pub struct Config {
    pub listen_addr: SocketAddr,
    /// Threads that serve connections.
    pub workers: NonZeroUsize,
    pub api_keys: BTreeSet<SecretHash>,
    pub namespaces: Namespaces,
    /// Whether clients may connect without a token.
    pub allow_anonymous: bool,
    pub log_filter: EnvFilter,
    pub shutdown_timeout: Duration,
    pub timeouts: Timeouts,
    /// Variables with the app's prefix that no setting uses, reported once logging works.
    pub unknown_variables: Vec<String>,
}

/// How long the server waits for a client.
#[derive(Clone, Debug)]
pub struct Timeouts {
    /// Time to send `connect`.
    pub connect: Duration,
    pub ping_interval: Duration,
    /// Time to answer a ping.
    pub pong: Duration,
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
        Self::from_variables(std::env::vars_os())
    }

    fn from_variables(
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, ConfigError> {
        let mut env = EnvReader::new(variables);

        let listen_addr = listen_addr(&mut env);
        let workers = env.parsed(
            "WORKERS",
            available_parallelism().unwrap_or(NonZeroUsize::MIN),
        );
        let api_keys = env
            .optional_toml("API_KEYS")
            .and_then(|entries| resolved(&mut env, "API_KEYS", api_keys::resolve(entries)))
            .unwrap_or_default();
        let namespaces = env
            .optional_toml("NAMESPACES")
            .and_then(|entries| resolved(&mut env, "NAMESPACES", namespaces::resolve(entries)))
            .unwrap_or_default();
        let allow_anonymous = env.parsed("ALLOW_ANONYMOUS", false);
        let log_filter = env.parsed("LOG", EnvFilter::new("info"));
        let shutdown_timeout = seconds(&mut env, "SHUTDOWN_TIMEOUT_SECONDS", 30);
        let timeouts = timeouts(&mut env);

        let (problems, unknown_variables) = env.finish();
        if !problems.is_empty() {
            return Err(ConfigError(problems));
        }
        Ok(Self {
            listen_addr,
            workers,
            api_keys,
            namespaces,
            allow_anonymous,
            log_filter,
            shutdown_timeout,
            timeouts,
            unknown_variables,
        })
    }
}

fn timeouts(env: &mut EnvReader) -> Timeouts {
    let timeouts = Timeouts {
        connect: seconds(env, "CONNECT_TIMEOUT_SECONDS", 10),
        ping_interval: seconds(env, "PING_INTERVAL_SECONDS", 25),
        pong: seconds(env, "PONG_TIMEOUT_SECONDS", 8),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn load(variables: &[(&str, &str)]) -> Result<Config, ConfigError> {
        Config::from_variables(
            variables
                .iter()
                .map(|(name, value)| (format!("SOUS_REALTIME_{name}").into(), value.into())),
        )
    }

    #[test]
    fn applies_defaults() {
        let config = load(&[]).unwrap();
        assert_eq!(config.listen_addr.port(), 8080);
        assert!(!config.allow_anonymous);
        assert!(config.api_keys.is_empty());
        assert!(config.namespaces.of("news").is_none());
    }

    #[test]
    fn lists_all_problems_at_once_without_values() {
        let changes = [
            ("WORKERS", "0"),
            ("PONG_TIMEOUT_SECONDS", "25"),
            ("ALLOW_ANONYMOUS", "hunter2"),
            ("LOG", "sous_realtime=loud"),
            ("API_KEYS", "[web]\nsecret_sha256 = \"hunter2\""),
            ("NAMESPACES", "[chat]\nhunter2"),
        ];
        let message = load(&changes).err().unwrap().to_string();
        for (name, _) in changes {
            let name = format!("SOUS_REALTIME_{name} ");
            assert!(message.contains(&name), "{message}");
        }
        assert!(!message.contains("hunter2"), "{message}");
    }
}
