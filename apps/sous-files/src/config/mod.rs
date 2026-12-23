//! Process configuration, read once at startup from environment variables.

mod env;

use std::{
    ffi::OsString,
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    time::Duration,
};

use tracing_subscriber::EnvFilter;
use url::Url;

use env::EnvReader;

const POSTGRES_PARAMETERS: [&str; 7] = [
    "application_name",
    "host",
    "options",
    "sslcert",
    "sslkey",
    "sslmode",
    "sslrootcert",
];

pub struct Config {
    pub listen_addr: SocketAddr,
    pub database: DatabaseConfig,
    pub log_filter: EnvFilter,
    pub shutdown_timeout: Duration,
    /// Variables with the app's prefix that no setting uses, reported once logging works.
    pub unknown_variables: Vec<String>,
}

pub struct DatabaseConfig {
    pub url: DatabaseUrl,
    pub max_connections: u32,
}

pub enum DatabaseUrl {
    Sqlite(String),
    Postgres(String),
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
        let database = DatabaseConfig {
            url: database_url(&mut env),
            max_connections: env
                .parsed("DATABASE_MAX_CONNECTIONS", NonZeroU32::new(16).unwrap())
                .get(),
        };
        let log_filter = env.parsed("LOG", EnvFilter::new("info"));
        let shutdown_timeout =
            Duration::from_secs(env.parsed("SHUTDOWN_TIMEOUT_SECONDS", 30_u32).into());

        let (problems, unknown_variables) = env.finish();
        if !problems.is_empty() {
            return Err(ConfigError(problems));
        }
        Ok(Self {
            listen_addr,
            database,
            log_filter,
            shutdown_timeout,
            unknown_variables,
        })
    }
}

fn database_url(env: &mut EnvReader) -> DatabaseUrl {
    let url = env.required("DATABASE_URL");
    let (problem, url) = if let Some(rest) = url.strip_prefix("sqlite:") {
        (sqlite_url_problem(rest), DatabaseUrl::Sqlite(url))
    } else if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        (postgres_url_problem(&url), DatabaseUrl::Postgres(url))
    } else {
        let problem = "must start with sqlite: or postgres://".to_owned();
        // An empty value is already reported as missing.
        (
            (!url.is_empty()).then_some(problem),
            DatabaseUrl::Postgres(url),
        )
    };
    if let Some(problem) = problem {
        env.problem("DATABASE_URL", problem);
    }
    url
}

/// A database in memory would lose every acknowledged upload.
fn sqlite_url_problem(rest: &str) -> Option<String> {
    let (path, parameters) = rest.split_once('?').unwrap_or((rest, ""));
    let is_file = !path.trim_start_matches('/').is_empty()
        && !path.contains(":memory:")
        && !parameters.contains("mode=memory");
    (!is_file).then(|| "must name a SQLite file".to_owned())
}

/// The name of an unsupported parameter stays out of the message: with an unescaped `?`
/// in the password, it is part of the password.
fn postgres_url_problem(url: &str) -> Option<String> {
    let url = match Url::parse(url) {
        Ok(url) => url,
        Err(error) => return Some(format!("is invalid: {error}")),
    };
    let is_supported = url
        .query_pairs()
        .all(|(name, _)| POSTGRES_PARAMETERS.contains(&name.as_ref()));
    (!is_supported).then(|| {
        format!(
            "has an unsupported parameter, expected only {}",
            POSTGRES_PARAMETERS.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(variables: &[(&str, &str)]) -> Result<Config, ConfigError> {
        Config::from_variables(
            variables
                .iter()
                .map(|(name, value)| (format!("SOUS_FILES_{name}").into(), value.into())),
        )
    }

    #[test]
    fn applies_defaults() {
        let config = load(&[("DATABASE_URL", "sqlite:///data/sous-files.db")]).unwrap();
        assert_eq!(config.listen_addr.port(), 8080);
        assert_eq!(config.database.max_connections, 16);
        assert_eq!(config.shutdown_timeout, Duration::from_secs(30));
    }

    #[test]
    fn lists_all_problems_at_once_without_values() {
        let message = load(&[
            ("DATABASE_URL", "mysql://user:hunter2@host/db"),
            ("DATABASE_MAX_CONNECTIONS", "0"),
            ("LOG", "sous_files=loud"),
        ])
        .err()
        .unwrap()
        .to_string();
        for name in ["DATABASE_URL", "DATABASE_MAX_CONNECTIONS", "LOG"] {
            assert!(
                message.contains(&format!("SOUS_FILES_{name} ")),
                "{message}"
            );
        }
        assert!(!message.contains("hunter2"), "{message}");
    }

    #[test]
    fn rejects_unusable_database_urls() {
        for url in [
            "sqlite:",
            "sqlite::memory:",
            "sqlite://data.db?mode=memory",
            "postgres://user:hunter2@host:port/db",
            "postgres://host/db?sslpassword=hunter2",
            "postgres://user:12?hunter2@host/db",
        ] {
            let message = load(&[("DATABASE_URL", url)]).err().unwrap().to_string();
            assert!(!message.contains("hunter2"), "{message}");
        }
    }

    #[test]
    fn accepts_a_postgres_url_with_tls() {
        let url = "postgres://user:password@host/db?sslmode=verify-full";
        assert!(load(&[("DATABASE_URL", url)]).is_ok());
    }

    #[test]
    fn hides_a_secret_put_in_the_file_variable() {
        let message = load(&[("DATABASE_URL_FILE", "postgres://user:hunter2@host/db")])
            .err()
            .unwrap()
            .to_string();
        assert!(
            message.contains("SOUS_FILES_DATABASE_URL_FILE"),
            "{message}"
        );
        assert!(!message.contains("hunter2"), "{message}");
    }
}
