//! The command line, and the plan that a scenario makes from it.

use std::{
    net::{SocketAddr, ToSocketAddrs},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{payload, protocol::Encoding};

#[derive(Clone, Debug)]
pub struct Options {
    pub scenario: String,
    pub plan: Plan,
    pub address: SocketAddr,
    pub api_key: String,
    /// Asked until it answers with success, before anything else.
    pub health_path: Option<String>,
    /// Asked before the memory is read, for servers whose memory holds garbage until then.
    pub garbage_path: Option<String>,
    /// How long the server has to give memory back after each time.
    pub garbage_wait: Duration,
    /// The directory of the server under test.
    pub cgroup: Option<PathBuf>,
    pub encoding: Encoding,
    pub payload_len: usize,
    pub threads: u64,
    pub api_connections: u64,
    pub source_addresses: u32,
    pub warm_up: Duration,
    pub window: Duration,
    /// How long the last messages may take after the window.
    pub patience: Duration,
}

/// What the threads do. A scenario is only a plan, so a new one needs new code only for steps
/// that no plan has yet.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Connections that are open before the messages start and stay so.
    pub connections: u64,
    /// Connection `n` subscribes to channel `n % channels`.
    pub channels: u64,
    /// Messages per second to all channels together.
    pub rate: u64,
    pub publisher: Publisher,
    /// Connections in progress that are closed after they have subscribed, each followed by
    /// the next one.
    pub replaced: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Publisher {
    HttpApi,
    /// The subscribers take turns.
    Subscribers,
}

impl Plan {
    pub fn subscribers_per_channel(&self) -> u64 {
        self.connections / self.channels
    }
}

impl Options {
    /// Ports of one source address to use at most. Linux has 28,232 for connections by default.
    const CONNECTIONS_PER_ADDRESS: u64 = 20_000;

    /// Closed connections keep their port for a minute.
    const ADDRESSES_FOR_REPLACED: u32 = 200;

    pub fn from_arguments(arguments: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        // Cargo adds `--bench`.
        let mut arguments = arguments.filter(|name| name != "--bench");
        let scenario = arguments.next().unwrap_or_default();
        let (mut connections, mut channels, mut subscribers, mut in_progress) = (1000, 100, 10, 64);
        let mut rate = 1000;
        let mut options = Self {
            scenario,
            plan: Plan {
                connections: 0,
                channels: 1,
                rate: 0,
                publisher: Publisher::HttpApi,
                replaced: 0,
            },
            address: ([127, 0, 0, 1], 8080).into(),
            api_key: String::new(),
            health_path: None,
            garbage_path: None,
            garbage_wait: Duration::from_secs(5),
            cgroup: None,
            encoding: Encoding::Json,
            payload_len: 128,
            threads: 2,
            api_connections: 16,
            source_addresses: 1,
            warm_up: Duration::from_secs(2),
            window: Duration::from_secs(10),
            patience: Duration::from_secs(10),
        };
        while let Some(name) = arguments.next() {
            let value = arguments
                .next()
                .with_context(|| format!("{name} needs a value"))?;
            let number = || {
                value
                    .parse::<u64>()
                    .with_context(|| format!("{name} needs a number"))
            };
            let seconds = || number().map(Duration::from_secs);
            match name.as_str() {
                "--url" => {
                    let authority = value.trim_start_matches("http://").trim_end_matches('/');
                    let mut addresses = authority.to_socket_addrs().context("--url")?;
                    options.address = addresses.next().context("--url has no address")?;
                }
                "--api-key" => options.api_key = value,
                "--health-path" => options.health_path = Some(value),
                "--garbage-path" => options.garbage_path = Some(value),
                "--garbage-wait" => options.garbage_wait = seconds()?,
                "--cgroup" => options.cgroup = Some(value.into()),
                "--encoding" => {
                    options.encoding = match value.as_str() {
                        "json" => Encoding::Json,
                        "protobuf" => Encoding::Protobuf,
                        _ => bail!("--encoding is json or protobuf"),
                    }
                }
                "--payload" => options.payload_len = number()? as usize,
                "--threads" => options.threads = number()?,
                "--api-connections" => options.api_connections = number()?,
                "--warm-up" => options.warm_up = seconds()?,
                "--seconds" => options.window = seconds()?,
                "--patience" => options.patience = seconds()?,
                "--connections" => connections = number()?,
                "--channels" => channels = number()?,
                "--subscribers" => subscribers = number()?,
                "--rate" => rate = number()?,
                "--in-progress" => in_progress = number()?,
                _ => bail!("unknown option {name}"),
            }
        }
        let messages = |channels, publisher| Plan {
            connections: channels * subscribers,
            channels,
            rate,
            publisher,
            replaced: 0,
        };
        options.plan = match options.scenario.as_str() {
            "idle" => Plan {
                connections,
                channels: connections,
                rate: 0,
                ..options.plan
            },
            "fanout" => messages(1, Publisher::HttpApi),
            "channels" => messages(channels, Publisher::HttpApi),
            "publishers" => messages(channels, Publisher::Subscribers),
            "connect" => Plan {
                channels,
                replaced: in_progress,
                ..options.plan
            },
            name => bail!(
                "the scenarios are idle, fanout, channels, publishers and connect, not {name:?}"
            ),
        };
        let plan = &options.plan;
        // Only Linux answers on all of 127.0.0.0/8 without further setup.
        let source_addresses = if !cfg!(target_os = "linux") {
            1
        } else if plan.replaced > 0 {
            Self::ADDRESSES_FOR_REPLACED
        } else {
            plan.connections.div_ceil(Self::CONNECTIONS_PER_ADDRESS) as u32
        };
        options.source_addresses = source_addresses.max(1);
        if options.threads == 0 || options.api_connections == 0 || plan.channels == 0 {
            bail!("there must be a thread, a connection to the API and a channel");
        }
        if options.payload_len < payload::MIN_LEN {
            bail!("a payload has at least {} bytes", payload::MIN_LEN);
        }
        if options.window.is_zero() {
            bail!("the window has at least one second");
        }
        Ok(options)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "connections": self.plan.connections,
            "channels": self.plan.channels,
            "messages_per_second": self.plan.rate,
            "publisher": match self.plan.publisher {
                Publisher::HttpApi => "http-api",
                Publisher::Subscribers => "subscribers",
            },
            "connections_in_progress": self.plan.replaced,
            "encoding": match self.encoding {
                Encoding::Json => "json",
                Encoding::Protobuf => "protobuf",
            },
            "payload_bytes": self.payload_len,
            "threads": self.threads,
            "api_connections": self.api_connections,
            "source_addresses": self.source_addresses,
            "warm_up_seconds": self.warm_up.as_secs(),
            "window_seconds": self.window.as_secs(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> anyhow::Result<Options> {
        Options::from_arguments(line.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn makes_a_plan_for_each_scenario() {
        let plan = |line: &str| {
            let plan = parse(line).unwrap().plan;
            let is_through_api = plan.publisher == Publisher::HttpApi;
            (
                plan.connections,
                plan.channels,
                plan.rate,
                is_through_api,
                plan.replaced,
            )
        };
        assert_eq!(plan("idle --connections 50"), (50, 50, 0, true, 0));
        assert_eq!(plan("fanout --subscribers 7 --rate 3"), (7, 1, 3, true, 0));
        let options = "--channels 5 --subscribers 7 --rate 3 --bench";
        assert_eq!(plan(&format!("channels {options}")), (35, 5, 3, true, 0));
        assert_eq!(plan(&format!("publishers {options}")), (35, 5, 3, false, 0));
        assert_eq!(
            plan("connect --channels 5 --in-progress 9"),
            (0, 5, 0, true, 9)
        );
    }

    #[test]
    fn refuses_what_it_cannot_do() {
        for line in [
            "",
            "unknown",
            "idle --connections",
            "idle --connections many",
            "idle --unknown 1",
            "fanout --payload 10",
            "fanout --threads 0",
            "fanout --encoding xml",
            "fanout --seconds 0",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
        let options = parse("idle --url http://127.0.0.1:9000/").unwrap();
        assert_eq!(options.address.port(), 9000);
    }
}
