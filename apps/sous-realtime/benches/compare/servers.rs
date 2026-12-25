//! The servers that can be compared, and all of their configuration.

use std::collections::BTreeMap;

use anyhow::{Context, bail};
use serde_json::{Value, json};

pub const API_KEY: &str = "bench-key";

const CENTRIFUGO_IMAGE: &str = "centrifugo/centrifugo:v6.10.6@sha256:dd6be8f36884d40c4e71196881b53afd0c10022133facb0d81acff585c4bc0fc";

/// The image of this app is built with the tag [`CURRENT`]. Another tag, such as one that was
/// put on an earlier build, compares two versions.
const SOUS_REALTIME_IMAGE: &str = "sous-realtime-bench";
const CURRENT: &str = "server";

/// Of the API key, as `printf bench-key | sha256sum` prints it.
const API_KEYS_OF_SOUS_REALTIME: &str = "[bench]
secret_sha256 = \"b0962662e937d44c699c8305d90cbf190b3150c59b13863d1380b5cc3c711bb7\"
";

const NAMESPACES_OF_SOUS_REALTIME: &str = "[default]
allow_subscribe_for_client = true
allow_subscribe_for_anonymous = true
allow_publish_for_client = true
allow_publish_for_anonymous = true
";

const NO_LIMIT: &str = "4294967295";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    SousRealtime,
    Centrifugo,
}

#[derive(Clone, Debug)]
pub struct Server {
    /// As on the command line, such as `sous-realtime`, `sous-realtime@tag` or
    /// `centrifugo+NAME=value`.
    pub label: String,
    pub kind: Kind,
    pub image: String,
    extra_settings: Vec<(String, String)>,
}

/// What the documentation at <https://centrifugal.dev/docs> recommends, and what makes both
/// servers do the same work.
///
/// Smaller buffers and the buffer pool are recommended for connections with few messages, so only
/// `idle` has them. Compression and the settings of Centrifugo PRO are not used.
const CENTRIFUGO: &[(&str, &str)] = &[
    ("CENTRIFUGO_LOG_LEVEL", "error"),
    // The container has no network.
    ("CENTRIFUGO_USAGE_STATS_DISABLED", "true"),
    ("CENTRIFUGO_HTTP_API_KEY", API_KEY),
    ("CENTRIFUGO_HEALTH_ENABLED", "true"),
    // No server has to check tokens, and the permissions are as simple as they can be.
    (
        "CENTRIFUGO_CLIENT_ALLOW_ANONYMOUS_CONNECT_WITHOUT_TOKEN",
        "true",
    ),
    (
        "CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_ALLOW_SUBSCRIBE_FOR_CLIENT",
        "true",
    ),
    (
        "CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_ALLOW_SUBSCRIBE_FOR_ANONYMOUS",
        "true",
    ),
    (
        "CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_ALLOW_PUBLISH_FOR_CLIENT",
        "true",
    ),
    (
        "CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_ALLOW_PUBLISH_FOR_ANONYMOUS",
        "true",
    ),
];

/// Only for `idle`.
const CENTRIFUGO_IDLE: &[(&str, &str)] = &[
    // From transports/websocket.
    ("CENTRIFUGO_WEBSOCKET_USE_WRITE_BUFFER_POOL", "true"),
    ("CENTRIFUGO_WEBSOCKET_READ_BUFFER_SIZE", "512"),
    // Lets the harness collect garbage before it reads the memory.
    ("CENTRIFUGO_DEBUG_ENABLED", "true"),
];

impl Server {
    pub fn parse(label: &str) -> anyhow::Result<Self> {
        let mut parts = label.split('+');
        let name = parts.next().unwrap_or_default();
        let (kind, image) = match name.split_once('@') {
            None if name == "centrifugo" => (Kind::Centrifugo, CENTRIFUGO_IMAGE.to_owned()),
            None if name == "sous-realtime" => (Kind::SousRealtime, current_image()),
            Some(("sous-realtime", tag)) => {
                (Kind::SousRealtime, format!("{SOUS_REALTIME_IMAGE}:{tag}"))
            }
            _ => bail!("the servers are sous-realtime and centrifugo, not {label:?}"),
        };
        let extra_settings = parts.map(|part| {
            let (name, value) = part.split_once('=').context("a setting is NAME=value")?;
            Ok((name.to_owned(), value.to_owned()))
        });
        Ok(Self {
            label: label.to_owned(),
            kind,
            image,
            extra_settings: extra_settings.collect::<anyhow::Result<_>>()?,
        })
    }

    /// The environment variables for a scenario.
    pub fn settings(&self, scenario: &str) -> Vec<(&str, &str)> {
        let mut settings = match self.kind {
            Kind::SousRealtime => vec![
                ("SOUS_REALTIME_LOG", "error"),
                ("SOUS_REALTIME_API_KEYS", API_KEYS_OF_SOUS_REALTIME),
                ("SOUS_REALTIME_NAMESPACES", NAMESPACES_OF_SOUS_REALTIME),
                ("SOUS_REALTIME_ALLOW_ANONYMOUS", "true"),
                // Publishers send as fast as they can.
                ("SOUS_REALTIME_MAX_COMMANDS_PER_SECOND", NO_LIMIT),
            ],
            Kind::Centrifugo if scenario == "idle" => [CENTRIFUGO, CENTRIFUGO_IDLE].concat(),
            Kind::Centrifugo => CENTRIFUGO.to_vec(),
        };
        let extra_settings = self.extra_settings.iter();
        for (name, value) in extra_settings.map(|(name, value)| (name.as_str(), value.as_str())) {
            settings.retain(|(existing, _)| *existing != name);
            settings.push((name, value));
        }
        settings
    }

    /// The options of the load generator that depend on the server.
    pub fn load_arguments(&self, scenario: &str) -> &'static [&'static str] {
        match (self.kind, scenario) {
            (Kind::SousRealtime, _) => &[
                "--url",
                "http://127.0.0.1:8080",
                "--health-path",
                "/health/ready",
            ],
            // Go keeps garbage in memory until it is worth collecting. The authors of
            // Centrifugo measure idle connections after a collection too, see
            // <https://centrifugal.dev/blog/2026/08/17/tuning-idle-connections>.
            (Kind::Centrifugo, "idle") => &[
                "--url",
                "http://127.0.0.1:8000",
                "--health-path",
                "/health",
                "--garbage-path",
                "/debug/pprof/heap?gc=1",
            ],
            (Kind::Centrifugo, _) => {
                &["--url", "http://127.0.0.1:8000", "--health-path", "/health"]
            }
        }
    }

    pub fn to_json(&self, scenario: &str) -> Value {
        let settings: BTreeMap<_, _> = self.settings(scenario).into_iter().collect();
        json!({ "server": self.label, "settings": settings })
    }
}

/// The image that the comparison builds.
pub fn current_image() -> String {
    format!("{SOUS_REALTIME_IMAGE}:{CURRENT}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_of_the_command_line_replace_the_others() {
        let server = Server::parse("centrifugo+CENTRIFUGO_LOG_LEVEL=info+GOGC=200").unwrap();
        let settings = server.settings("fanout");
        let value = |name: &str| {
            let mut found = settings.iter().filter(|(existing, _)| *existing == name);
            let value = found.next().map(|(_, value)| *value);
            assert!(found.next().is_none(), "{name} is set twice");
            value
        };
        assert_eq!(value("CENTRIFUGO_LOG_LEVEL"), Some("info"));
        assert_eq!(value("GOGC"), Some("200"));
        assert_eq!(value("CENTRIFUGO_HTTP_API_KEY"), Some(API_KEY));
    }

    #[test]
    fn a_tag_chooses_another_version() {
        let image = |label| Server::parse(label).unwrap().image;
        assert_eq!(image("sous-realtime"), "sous-realtime-bench:server");
        assert_eq!(image("sous-realtime@old+A=1"), "sous-realtime-bench:old");
    }

    #[test]
    fn refuses_unknown_servers() {
        assert!(Server::parse("other").is_err());
        assert!(Server::parse("centrifugo@old").is_err());
        assert!(Server::parse("centrifugo+GOGC").is_err());
    }
}
