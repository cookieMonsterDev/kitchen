//! The servers that can be compared, and all of their configuration.

use std::collections::BTreeMap;

use anyhow::{Context, bail};

use crate::scenarios::{Scenario, Workload};

pub const API_KEY: &str = "bench-key";

const CENTRIFUGO_IMAGE: &str = "centrifugo/centrifugo:v6.10.6@sha256:dd6be8f36884d40c4e71196881b53afd0c10022133facb0d81acff585c4bc0fc";

/// What the nodes of both servers share.
pub const REDIS_IMAGE: &str =
    "redis:8.12.2-alpine@sha256:7c001f908c1ff6b7cb87fabf75dce17abea4de0f4a4a1e26d94a43a7c2a4ddb2";
const REDIS_URL: &str = "redis://127.0.0.1:6379";

/// The comparison builds these two images.
pub const SERVER_IMAGE: &str = "sous-realtime-bench:server";
pub const LOAD_IMAGE: &str = "sous-realtime-bench:load";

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
/// Compression and the settings of Centrifugo PRO are not used.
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

/// Needs less memory for connections with few messages, from transports/websocket. In `recovery`,
/// this was 11% less on one node and 18% on two. The clients were back 8% later on one and 7% earlier
/// on two, which can be chance.
const CENTRIFUGO_SMALL_BUFFERS: &[(&str, &str)] = &[
    ("CENTRIFUGO_WEBSOCKET_USE_WRITE_BUFFER_POOL", "true"),
    ("CENTRIFUGO_WEBSOCKET_READ_BUFFER_SIZE", "512"),
];

/// Lets the harness collect garbage before it reads the memory.
const CENTRIFUGO_DEBUG: &[(&str, &str)] = &[("CENTRIFUGO_DEBUG_ENABLED", "true")];

/// From server/history_and_recovery. sous-realtime keeps the same.
const CENTRIFUGO_RECOVERY: &[(&str, &str)] = &[
    ("CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_HISTORY_SIZE", "100"),
    ("CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_HISTORY_TTL", "300s"),
    (
        "CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_FORCE_RECOVERY",
        "true",
    ),
];

/// From server/presence.
const CENTRIFUGO_PRESENCE: &[(&str, &str)] =
    &[("CENTRIFUGO_CHANNEL_WITHOUT_NAMESPACE_PRESENCE", "true")];

/// Only for several nodes, from server/engines. The history is in streams by default. The option
/// `presence_user_mapping` is for channels with very many subscribers and costs memory, so it is not
/// used.
const CENTRIFUGO_REDIS: &[(&str, &str)] = &[
    ("CENTRIFUGO_ENGINE_TYPE", "redis"),
    ("CENTRIFUGO_ENGINE_REDIS_ADDRESS", REDIS_URL),
    // Redis starts at the same time.
    ("CENTRIFUGO_ENGINE_REDIS_STARTUP_WAIT_TIMEOUT", "30s"),
    // Makes presence cheaper from Redis 7.4 on.
    ("CENTRIFUGO_ENGINE_REDIS_PRESENCE_HASH_FIELD_TTL", "true"),
];

impl Server {
    pub fn parse(label: &str) -> anyhow::Result<Self> {
        let mut parts = label.split('+');
        let name = parts.next().unwrap_or_default();
        let (kind, image) = match name.split_once('@') {
            None if name == "centrifugo" => (Kind::Centrifugo, CENTRIFUGO_IMAGE.to_owned()),
            None if name == "sous-realtime" => (Kind::SousRealtime, SERVER_IMAGE.to_owned()),
            // An earlier build that somebody has given this tag.
            Some(("sous-realtime", tag)) => {
                (Kind::SousRealtime, format!("sous-realtime-bench:{tag}"))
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

    /// For readers.
    pub fn name(&self) -> &str {
        if self.label == "centrifugo" {
            "Centrifugo"
        } else {
            &self.label
        }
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
                let options = match scenario.workload {
                    Workload::Recovery => "history_size = 100\nhistory_ttl = \"5m\"\n",
                    Workload::Presence => "presence = true\n",
                    Workload::Activity => "[default.activity.typing]\n",
                    Workload::Idle
                    | Workload::Connect
                    | Workload::Fanout
                    | Workload::Channels
                    | Workload::Publishers => "",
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
                let more: &[&[_]] = match scenario.workload {
                    Workload::Idle => &[CENTRIFUGO_SMALL_BUFFERS, CENTRIFUGO_DEBUG],
                    Workload::Recovery => &[CENTRIFUGO_SMALL_BUFFERS, CENTRIFUGO_RECOVERY],
                    Workload::Presence => &[CENTRIFUGO_PRESENCE],
                    Workload::Connect
                    | Workload::Fanout
                    | Workload::Channels
                    | Workload::Publishers
                    | Workload::Activity => &[],
                };
                more.iter()
                    .copied()
                    .flatten()
                    .for_each(|(name, value)| set(name, value));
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
        if scenario.workload == Workload::Activity {
            arguments.extend(["--activity", activity]);
        }
        // Go keeps garbage in memory until it is worth collecting. The authors of Centrifugo
        // measure idle connections after a collection too, see
        // <https://centrifugal.dev/blog/2026/08/17/tuning-idle-connections>.
        if self.kind == Kind::Centrifugo && scenario.workload == Workload::Idle {
            arguments.extend(["--garbage-path", "/debug/pprof/heap?gc=1"]);
        }
        arguments.into_iter().map(str::to_owned).collect()
    }

    pub fn settings_of_nodes(&self, scenario: &Scenario) -> Vec<BTreeMap<String, String>> {
        let nodes = 0..scenario.nodes;
        nodes.map(|node| self.settings(scenario, node)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario(workload: Workload, nodes: usize) -> Scenario {
        let mut all = Scenario::all(false).into_iter();
        all.find(|one| one.workload == workload && one.nodes == nodes)
            .unwrap()
    }

    #[test]
    fn settings_of_the_command_line_replace_the_others() {
        let server = Server::parse("centrifugo+CENTRIFUGO_LOG_LEVEL=info+GOGC=200").unwrap();
        let settings = server.settings(&scenario(Workload::Fanout, 1), 0);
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
            let alone = server.settings(&scenario(Workload::Fanout, 1), 0);
            assert!(!alone.contains_key(redis) && !alone.contains_key(port.0));
            let second = server.settings(&scenario(Workload::Fanout, 2), 1);
            assert_eq!(second[redis], REDIS_URL);
            assert_eq!(second[port.0], port.1);
            let load = server.load_arguments(&scenario(Workload::Fanout, 2));
            assert!(load[1].contains(','), "{load:?}");
        }
    }

    #[test]
    fn a_tag_chooses_another_version() {
        let image = |label| Server::parse(label).unwrap().image;
        assert_eq!(image("sous-realtime"), SERVER_IMAGE);
        assert_eq!(image("sous-realtime@old+A=1"), "sous-realtime-bench:old");
    }

    #[test]
    fn refuses_unknown_servers() {
        assert!(Server::parse("other").is_err());
        assert!(Server::parse("centrifugo@old").is_err());
        assert!(Server::parse("centrifugo+GOGC").is_err());
    }
}
