//! The servers that can be compared, and all of their configuration.

use std::collections::BTreeMap;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::scenarios::Scenario;

pub const API_KEY: &str = "bench-key";

const CENTRIFUGO_IMAGE: &str = "centrifugo/centrifugo:v6.10.6@sha256:dd6be8f36884d40c4e71196881b53afd0c10022133facb0d81acff585c4bc0fc";

/// What the nodes of both servers share.
pub const REDIS_IMAGE: &str =
    "redis:8.12.2-alpine@sha256:7c001f908c1ff6b7cb87fabf75dce17abea4de0f4a4a1e26d94a43a7c2a4ddb2";
const REDIS_URL: &str = "redis://127.0.0.1:6379";

/// The comparison builds these images with the tags of [`own_image`]. Another tag, such as one that
/// was put on an earlier build, compares two versions.
const OWN_IMAGES: &str = "sous-realtime-bench";

/// An environment variable with a name for this checkout, so that comparisons of several
/// checkouts on one machine do not replace the images of each other.
const CHECKOUT: &str = "SOUS_REALTIME_BENCH_CHECKOUT";

/// Of the API key, as `printf bench-key | sha256sum` prints it.
const API_KEYS_OF_SOUS_REALTIME: &str = "[bench]
secret_sha256 = \"b0962662e937d44c699c8305d90cbf190b3150c59b13863d1380b5cc3c711bb7\"
";

const SOUS_REALTIME: &[(&str, &str)] = &[
    ("SOUS_REALTIME_LOG", "error"),
    ("SOUS_REALTIME_API_KEYS", API_KEYS_OF_SOUS_REALTIME),
    ("SOUS_REALTIME_ALLOW_ANONYMOUS", "true"),
    // Publishers send as fast as they can.
    ("SOUS_REALTIME_MAX_COMMANDS_PER_SECOND", "4294967295"),
];

const NAMESPACE_OF_SOUS_REALTIME: &str = "[default]
subscribe = \"everyone\"
publish = \"everyone\"
";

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

/// Only for `recovery`, from server/history_and_recovery. sous-realtime keeps the same.
const CENTRIFUGO_RECOVERY: &[(&str, &str)] = &[
    ("CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_HISTORY_SIZE", "100"),
    ("CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_HISTORY_TTL", "300s"),
    (
        "CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_FORCE_RECOVERY",
        "true",
    ),
];

/// Only for `presence`, from server/presence.
const CENTRIFUGO_PRESENCE: &[(&str, &str)] =
    &[("CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_PRESENCE", "true")];

/// Only for several nodes, from server/engines. The history is in streams by default.
const CENTRIFUGO_REDIS: &[(&str, &str)] = &[
    ("CENTRIFUGO_ENGINE_TYPE", "redis"),
    ("CENTRIFUGO_ENGINE_REDIS_ADDRESS", REDIS_URL),
    // Redis starts at the same time.
    ("CENTRIFUGO_ENGINE_REDIS_STARTUP_WAIT_TIMEOUT", "30s"),
];

impl Server {
    pub fn parse(label: &str) -> anyhow::Result<Self> {
        let mut parts = label.split('+');
        let name = parts.next().unwrap_or_default();
        let (kind, image) = match name.split_once('@') {
            None if name == "centrifugo" => (Kind::Centrifugo, CENTRIFUGO_IMAGE.to_owned()),
            None if name == "sous-realtime" => (Kind::SousRealtime, own_image("server")),
            Some(("sous-realtime", tag)) => (Kind::SousRealtime, format!("{OWN_IMAGES}:{tag}")),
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

    /// The environment variables of a node.
    pub fn settings(&self, scenario: &Scenario, node: usize) -> BTreeMap<String, String> {
        let mut settings = BTreeMap::new();
        let mut set = |name: &str, value: &str| {
            settings.insert(name.to_owned(), value.to_owned());
        };
        let port = self.port(node);
        match self.kind {
            Kind::SousRealtime => {
                SOUS_REALTIME
                    .iter()
                    .for_each(|(name, value)| set(name, value));
                let options = match scenario.name {
                    "recovery" => "history_size = 100\nhistory_ttl = \"5m\"\n",
                    "presence" => "presence = true\n",
                    "activity" => "[default.activity.typing]\n",
                    _ => "",
                };
                let namespace = format!("{NAMESPACE_OF_SOUS_REALTIME}{options}");
                set("SOUS_REALTIME_NAMESPACES", &namespace);
                if scenario.nodes > 1 {
                    set("SOUS_REALTIME_LISTEN_ADDR", &format!("0.0.0.0:{port}"));
                    set("SOUS_REALTIME_REDIS_URL", REDIS_URL);
                    set("SOUS_REALTIME_REDIS_PREFIX", "bench");
                }
            }
            Kind::Centrifugo => {
                CENTRIFUGO.iter().for_each(|(name, value)| set(name, value));
                let more = match scenario.name {
                    "idle" => CENTRIFUGO_IDLE,
                    "recovery" => CENTRIFUGO_RECOVERY,
                    "presence" => CENTRIFUGO_PRESENCE,
                    _ => &[],
                };
                more.iter().for_each(|(name, value)| set(name, value));
                if scenario.nodes > 1 {
                    CENTRIFUGO_REDIS
                        .iter()
                        .for_each(|(name, value)| set(name, value));
                    set("CENTRIFUGO_HTTP_SERVER_PORT", &port.to_string());
                }
            }
        }
        settings.extend(self.extra_settings.iter().cloned());
        settings
    }

    /// The nodes share the interface, so each has a port of its own.
    fn port(&self, node: usize) -> usize {
        let first = match self.kind {
            Kind::SousRealtime => 8080,
            Kind::Centrifugo => 8000,
        };
        first + node
    }

    /// The options of the load generator that depend on the server.
    pub fn load_arguments(&self, scenario: &Scenario) -> Vec<String> {
        let urls = (0..scenario.nodes).map(|node| format!("http://127.0.0.1:{}", self.port(node)));
        let urls = urls.collect::<Vec<_>>().join(",");
        let (health_path, activity) = match self.kind {
            Kind::SousRealtime => ("/health/ready", "built-in"),
            Kind::Centrifugo => ("/health", "publications"),
        };
        let mut arguments = vec!["--url", &urls, "--health-path", health_path];
        if scenario.name == "activity" {
            arguments.extend(["--activity", activity]);
        }
        // Go keeps garbage in memory until it is worth collecting. The authors of Centrifugo
        // measure idle connections after a collection too, see
        // <https://centrifugal.dev/blog/2026/08/17/tuning-idle-connections>.
        if self.kind == Kind::Centrifugo && scenario.name == "idle" {
            arguments.extend(["--garbage-path", "/debug/pprof/heap?gc=1"]);
        }
        arguments.into_iter().map(str::to_owned).collect()
    }

    pub fn to_json(&self, scenario: &Scenario) -> Value {
        let settings = (0..scenario.nodes).map(|node| self.settings(scenario, node));
        json!({ "server": self.label, "settings_of_nodes": settings.collect::<Vec<_>>() })
    }
}

/// The name of an image that the comparison builds.
pub fn own_image(target: &str) -> String {
    format!("{OWN_IMAGES}:{target}{}", checkout())
}

/// Empty, or the name of the checkout after a hyphen.
pub fn checkout() -> String {
    std::env::var(CHECKOUT).map_or(String::new(), |name| format!("-{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario(name: &str, nodes: usize) -> Scenario {
        let mut all = Scenario::all(false).into_iter();
        all.find(|one| one.name == name && one.nodes == nodes)
            .unwrap()
    }

    #[test]
    fn settings_of_the_command_line_replace_the_others() {
        let server = Server::parse("centrifugo+CENTRIFUGO_LOG_LEVEL=info+GOGC=200").unwrap();
        let settings = server.settings(&scenario("fanout", 1), 0);
        assert_eq!(settings["CENTRIFUGO_LOG_LEVEL"], "info");
        assert_eq!(settings["GOGC"], "200");
        assert_eq!(settings["CENTRIFUGO_HTTP_API_KEY"], API_KEY);
    }

    #[test]
    fn only_nodes_that_share_something_have_redis() {
        for (label, redis, port) in [
            (
                "sous-realtime",
                "SOUS_REALTIME_REDIS_URL",
                ("SOUS_REALTIME_LISTEN_ADDR", "0.0.0.0:8081"),
            ),
            (
                "centrifugo",
                "CENTRIFUGO_ENGINE_REDIS_ADDRESS",
                ("CENTRIFUGO_HTTP_SERVER_PORT", "8001"),
            ),
        ] {
            let server = Server::parse(label).unwrap();
            let alone = server.settings(&scenario("fanout", 1), 0);
            assert!(!alone.contains_key(redis) && !alone.contains_key(port.0));
            let second = server.settings(&scenario("fanout", 2), 1);
            assert_eq!(second[redis], REDIS_URL);
            assert_eq!(second[port.0], port.1);
            let load = server.load_arguments(&scenario("fanout", 2));
            assert!(load[1].contains(','), "{load:?}");
        }
    }

    #[test]
    fn a_tag_chooses_another_version() {
        let image = |label| Server::parse(label).unwrap().image;
        assert_eq!(image("sous-realtime"), own_image("server"));
        assert_eq!(image("sous-realtime@old+A=1"), "sous-realtime-bench:old");
    }

    #[test]
    fn refuses_unknown_servers() {
        assert!(Server::parse("other").is_err());
        assert!(Server::parse("centrifugo@old").is_err());
        assert!(Server::parse("centrifugo+GOGC").is_err());
    }
}
