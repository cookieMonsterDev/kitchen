//! The command line, and the plan that a scenario makes from it.

use std::{
    net::{SocketAddr, ToSocketAddrs},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{
    payload,
    protocol::{Encoding, channel_name},
};

#[derive(Clone, Debug)]
pub struct Options {
    pub scenario: String,
    pub plan: Plan,
    /// The nodes of the server. Only the first one gets requests to the server API.
    pub addresses: Vec<SocketAddr>,
    pub api_key: String,
    /// Asked until it answers with success, before anything else.
    pub health_path: Option<String>,
    /// Asked before the memory is read, for servers whose memory holds garbage until then.
    pub garbage_path: Option<String>,
    /// How long the server has to give memory back after each time.
    pub garbage_wait: Duration,
    /// The directories of the server under test, one for each node.
    pub cgroups: Vec<PathBuf>,
    pub redis_cgroup: Option<PathBuf>,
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
    pub action: Action,
    /// How often per second the action happens, in all channels together.
    pub rate: u64,
    /// When clients do it, these first connections take turns.
    pub actors: u64,
    /// How often per second the presence of a channel is read through the server API.
    pub presence_reads: u64,
    pub outage: Option<Outage>,
    /// Connections in progress that are closed after they have subscribed, each followed by
    /// the next one.
    pub replaced: u64,
}

/// What happens at a fixed rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    PublishThroughApi,
    PublishAsSubscriber,
    /// A client unsubscribes, or subscribes again.
    ChangeSubscription,
    /// A client begins, renews or ends what it does in the channel.
    ChangeActivity(ActivityStyle),
}

/// How clients tell others what they are doing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ActivityStyle {
    /// The server knows about it. Clients call it, and follow a feed.
    BuiltIn,
    /// Clients publish small messages to a second channel, and each receiver has its own timers.
    Publications,
}

impl ActivityStyle {
    /// The channel in which others learn about it.
    pub fn feed_name(self, channel: u64) -> String {
        match self {
            Self::BuiltIn => format!("activity:{}", channel_name(channel)),
            Self::Publications => format!("typing-{channel}"),
        }
    }
}

/// All connections are cut at the start of the window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Outage {
    /// The time after which the clients come back.
    pub duration: Duration,
    /// How many of them connect at the same time.
    pub in_progress: u64,
}

impl Plan {
    pub fn subscribers_per_channel(&self) -> u64 {
        self.connections / self.channels
    }

    /// Whether an actor that changes its subscription is in the channel after its turn in this
    /// round. Half of them only begin in the second round, so that about half are always there.
    pub fn is_in_channel(&self, round: u64, actor: u64) -> bool {
        (round + actor / self.channels) % 2 == 1
    }

    pub fn activity(&self) -> Option<ActivityStyle> {
        match self.action {
            Action::ChangeActivity(style) => Some(style),
            _ => None,
        }
    }

    /// Per second, if the server keeps up.
    pub fn offered_deliveries(&self) -> u64 {
        match self.action {
            // The answer to the client.
            Action::ChangeSubscription => self.rate,
            // Two of the four steps, because renewals tell nothing new.
            Action::ChangeActivity(_) => self.rate * self.subscribers_per_channel() / 2,
            _ => self.rate * self.subscribers_per_channel(),
        }
    }
}

impl Options {
    /// Ports of one source address to use at most. Linux has 28,232 for connections by default.
    const CONNECTIONS_PER_ADDRESS: u64 = 20_000;

    /// Closed connections keep their port for a minute.
    const ADDRESSES_FOR_REPLACED: u32 = 200;

    /// How many ports each client may need when it has to come back.
    const CONNECTIONS_IN_OUTAGE: u64 = 4;

    /// Steps of one client in an activity that are closer to each other than twice this could
    /// share a message.
    const MIN_STEP: Duration = Duration::from_millis(100);

    pub fn from_arguments(arguments: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        // Cargo adds `--bench`.
        let mut arguments = arguments.filter(|name| name != "--bench");
        let scenario = arguments.next().unwrap_or_default();
        let (mut connections, mut channels, mut subscribers, mut in_progress) = (1000, 100, 10, 64);
        let (mut rate, mut presence_reads, mut active) = (1000, 1000, 1);
        let mut outage = Duration::from_secs(5);
        let mut activity = ActivityStyle::BuiltIn;
        let mut options = Self {
            scenario,
            plan: Plan {
                connections: 0,
                channels: 1,
                action: Action::PublishThroughApi,
                rate: 0,
                actors: 0,
                presence_reads: 0,
                outage: None,
                replaced: 0,
            },
            addresses: vec![([127, 0, 0, 1], 8080).into()],
            api_key: String::new(),
            health_path: None,
            garbage_path: None,
            garbage_wait: Duration::from_secs(5),
            cgroups: Vec::new(),
            redis_cgroup: None,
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
                    let addresses = value.split(',').map(address);
                    options.addresses = addresses.collect::<anyhow::Result<_>>()?;
                }
                "--api-key" => options.api_key = value,
                "--health-path" => options.health_path = Some(value),
                "--garbage-path" => options.garbage_path = Some(value),
                "--garbage-wait" => options.garbage_wait = seconds()?,
                "--cgroup" => options.cgroups = value.split(',').map(PathBuf::from).collect(),
                "--redis-cgroup" => options.redis_cgroup = Some(value.into()),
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
                "--presence-reads" => presence_reads = number()?,
                "--active" => active = number()?,
                "--activity" => {
                    activity = match value.as_str() {
                        "built-in" => ActivityStyle::BuiltIn,
                        "publications" => ActivityStyle::Publications,
                        _ => bail!("--activity is built-in or publications"),
                    }
                }
                "--outage" => outage = seconds()?,
                "--in-progress" => in_progress = number()?,
                _ => bail!("unknown option {name}"),
            }
        }
        let nodes = options.addresses.len() as u64;
        let messages = |channels, action| Plan {
            connections: channels * subscribers,
            channels,
            action,
            rate,
            // All clients of the first node.
            actors: channels * subscribers.div_ceil(nodes.max(1)),
            ..options.plan
        };
        options.plan = match options.scenario.as_str() {
            "idle" => Plan {
                connections,
                channels: connections,
                ..options.plan
            },
            "fanout" => messages(1, Action::PublishThroughApi),
            "channels" => messages(channels, Action::PublishThroughApi),
            "publishers" => messages(channels, Action::PublishAsSubscriber),
            "connect" => Plan {
                channels,
                replaced: in_progress,
                ..options.plan
            },
            "recovery" => Plan {
                outage: Some(Outage {
                    duration: outage,
                    in_progress,
                }),
                ..messages(channels, Action::PublishThroughApi)
            },
            "presence" => Plan {
                presence_reads,
                // Those of all nodes, because each node has to tell the others.
                actors: channels * subscribers,
                ..messages(channels, Action::ChangeSubscription)
            },
            "activity" => Plan {
                actors: channels * active,
                ..messages(channels, Action::ChangeActivity(activity))
            },
            name => bail!(
                "the scenarios are idle, fanout, channels, publishers, connect, recovery, presence \
                 and activity, not {name:?}"
            ),
        };
        let plan = &options.plan;
        // Only Linux answers on all of 127.0.0.0/8 without further setup.
        let source_addresses = if !cfg!(target_os = "linux") {
            1
        } else if plan.replaced > 0 {
            Self::ADDRESSES_FOR_REPLACED
        } else {
            let connections_each = plan.outage.map_or(1, |_| Self::CONNECTIONS_IN_OUTAGE);
            let connections = plan.connections * connections_each;
            connections.div_ceil(Self::CONNECTIONS_PER_ADDRESS) as u32
        };
        options.source_addresses = source_addresses.max(1);
        if options.threads == 0 || options.api_connections == 0 || plan.channels == 0 {
            bail!("there must be a thread, a connection to the API and a channel");
        }
        if plan.connections > 0 && plan.subscribers_per_channel() < nodes {
            bail!("each channel needs a subscriber on each node");
        }
        if plan.actors > plan.connections {
            bail!("a channel cannot have more active clients than subscribers");
        }
        let step = plan.actors as f64 / plan.rate as f64;
        if plan.activity().is_some() && step < 2.0 * Self::MIN_STEP.as_secs_f64() {
            bail!("the rate is too high for so few active clients");
        }
        if plan
            .outage
            .is_some_and(|outage| outage.duration >= options.window)
        {
            bail!("the outage must end before the window");
        }
        if options.payload_len < payload::MIN_LEN {
            bail!("a payload has at least {} bytes", payload::MIN_LEN);
        }
        if options.window.is_zero() {
            bail!("the window has at least one second");
        }
        Ok(options)
    }

    /// How often something happens at this rate, with the warm-up.
    pub fn turns(&self, rate: u64) -> u64 {
        rate * (self.warm_up + self.window).as_secs()
    }

    /// The node that gets the requests to the server API.
    pub fn api_address(&self) -> SocketAddr {
        self.addresses[0]
    }

    /// The node for a connection. The first subscribers of each channel are on the first node, so
    /// all actors are there. With each attempt to come back, a client goes to the next node.
    pub fn address_for(&self, connection: u64, attempts: u32) -> SocketAddr {
        let nodes = self.addresses.len() as u64;
        let place = connection / self.plan.channels;
        let node = place * nodes / self.plan.subscribers_per_channel().max(1);
        self.addresses[((node + u64::from(attempts)) % nodes) as usize]
    }

    pub fn to_json(&self) -> Value {
        let plan = &self.plan;
        json!({
            "nodes": self.addresses.len(),
            "connections": plan.connections,
            "channels": plan.channels,
            "action": match plan.action {
                Action::PublishThroughApi => "publish-through-api",
                Action::PublishAsSubscriber => "publish-as-subscriber",
                Action::ChangeSubscription => "change-subscription",
                Action::ChangeActivity(ActivityStyle::BuiltIn) => "change-activity-built-in",
                Action::ChangeActivity(ActivityStyle::Publications) =>
                    "change-activity-with-publications",
            },
            "actions_per_second": plan.rate,
            "actors": plan.actors,
            "presence_reads_per_second": plan.presence_reads,
            "outage_seconds": plan.outage.map(|outage| outage.duration.as_secs()),
            "connections_in_progress": plan.outage.map_or(plan.replaced, |one| one.in_progress),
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

fn address(url: &str) -> anyhow::Result<SocketAddr> {
    let authority = url.trim_start_matches("http://").trim_end_matches('/');
    let mut addresses = authority.to_socket_addrs().context("--url")?;
    addresses.next().context("--url has no address")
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
            (plan.connections, plan.channels, plan.rate, plan.action)
        };
        let (api, publish) = (Action::PublishThroughApi, Action::PublishAsSubscriber);
        assert_eq!(plan("idle --connections 50"), (50, 50, 0, api));
        assert_eq!(plan("fanout --subscribers 7 --rate 3"), (7, 1, 3, api));
        let options = "--channels 5 --subscribers 7 --rate 3 --bench";
        assert_eq!(plan(&format!("channels {options}")), (35, 5, 3, api));
        assert_eq!(plan(&format!("publishers {options}")), (35, 5, 3, publish));

        let connect = parse("connect --channels 5 --in-progress 9").unwrap().plan;
        assert_eq!((connect.connections, connect.replaced), (0, 9));
        let options = format!("recovery {options} --outage 4 --in-progress 9");
        let outage = Outage {
            duration: Duration::from_secs(4),
            in_progress: 9,
        };
        assert_eq!(parse(&options).unwrap().plan.outage, Some(outage));
        let presence = parse("presence --rate 3 --presence-reads 6").unwrap().plan;
        assert_eq!(presence.action, Action::ChangeSubscription);
        assert_eq!((presence.presence_reads, presence.actors), (6, 1000));
        let activity = "activity --activity publications --active 2 --rate 100";
        let activity = parse(activity).unwrap().plan;
        assert_eq!(activity.activity(), Some(ActivityStyle::Publications));
        assert_eq!((activity.connections, activity.actors), (1000, 200));
    }

    #[test]
    fn spreads_the_subscribers_of_each_channel_over_the_nodes() {
        let line = "publishers --channels 3 --subscribers 5 \
                    --url http://127.0.0.1:1,http://127.0.0.1:2";
        let options = parse(line).unwrap();
        let ports = |attempts| {
            let connections = (0..15).step_by(3);
            let ports = connections.map(|one| options.address_for(one, attempts).port());
            ports.collect::<Vec<_>>()
        };
        assert_eq!(ports(0), [1, 1, 1, 2, 2]);
        assert_eq!(ports(1), [2, 2, 2, 1, 1]);
        assert_eq!(options.plan.actors, 9);
        let of_actors = (0..9).map(|actor| options.address_for(actor, 0));
        assert!(
            of_actors
                .into_iter()
                .all(|one| one == options.api_address())
        );
    }

    #[test]
    fn clients_come_and_go_on_all_nodes() {
        let line = "presence --channels 3 --subscribers 5 \
                    --url http://127.0.0.1:1,http://127.0.0.1:2";
        assert_eq!(parse(line).unwrap().plan.actors, 15);
    }

    #[test]
    fn half_of_the_clients_are_in_the_channel_in_each_round() {
        let plan = parse("presence --channels 3 --subscribers 4").unwrap().plan;
        for round in 0..4 {
            let is_in = (0..12).filter(|&actor| plan.is_in_channel(round, actor));
            assert_eq!(is_in.count(), 6);
        }
        assert_ne!(plan.is_in_channel(1, 5), plan.is_in_channel(2, 5));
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
            "fanout --subscribers 1 --url http://127.0.0.1:1,http://127.0.0.1:2",
            "activity --subscribers 2 --active 3",
            "activity --channels 10 --active 1 --rate 1000",
            "activity --activity unknown",
            "recovery --outage 10 --seconds 10",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
        let options = parse("idle --url http://127.0.0.1:9000/").unwrap();
        assert_eq!(options.api_address().port(), 9000);
    }
}
