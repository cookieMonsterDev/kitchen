//! What is measured, and how the results are read.

use anyhow::bail;
use serde_json::Value;

use crate::table::with_separators;

#[derive(Clone, Debug)]
pub struct Scenario {
    pub workload: Workload,
    pub load: Load,
    /// More than one share their messages through Redis.
    pub nodes: usize,
    /// Of the client protocol.
    pub encoding: Encoding,
    pub description: &'static str,
    /// Options of the load generator with a number.
    pub options: Vec<(String, u64)>,
}

/// What clients and the backend do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Workload {
    Idle,
    Connect,
    Fanout,
    Channels,
    Publishers,
    Recovery,
    Presence,
    Activity,
}

impl Workload {
    /// As the load generator knows it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Connect => "connect",
            Self::Fanout => "fanout",
            Self::Channels => "channels",
            Self::Publishers => "publishers",
            Self::Recovery => "recovery",
            Self::Presence => "presence",
            Self::Activity => "activity",
        }
    }
}

/// How much work a scenario is for Centrifugo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Load {
    /// The rate does not matter, or the server decides about it.
    Fixed,
    /// A small part of the rate that it sustains.
    Light,
    /// Half to two thirds of the rate that it sustains.
    Heavy,
    /// The highest rate that each server sustains, which has to be found.
    Highest,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Encoding {
    Json,
    Protobuf,
}

impl Encoding {
    pub fn parse(name: &str) -> anyhow::Result<Self> {
        match name {
            "json" => Ok(Self::Json),
            "protobuf" => Ok(Self::Protobuf),
            _ => bail!("the encodings are json and protobuf, not {name:?}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Protobuf => "protobuf",
        }
    }
}

impl Scenario {
    pub fn all(is_quick: bool) -> Vec<Self> {
        let mut scenarios = vec![
            // Both servers send a ping every 25 seconds, so each connection gets one in the window.
            // The warm-up is as long as they wait for clients that never say anything, so that
            // timers for that do not end in the window.
            Self::new(
                Workload::Idle,
                Load::Fixed,
                "each connection is subscribed to a channel of its own, and only pings are sent",
                &[("--connections", 20_000)],
                [10, 25],
            ),
            Self::new(
                Workload::Connect,
                Load::Fixed,
                "connections open, subscribe and close, as fast as the server allows",
                &[("--in-progress", 64), ("--channels", 1000)],
                [3, 15],
            ),
        ];
        scenarios.extend(Self::messages(1));
        scenarios.extend(Self::messages(2));
        let others = [
            Self::new(
                Workload::Recovery,
                Load::Fixed,
                "all connections are cut, and later the clients come back for what they missed",
                &[
                    ("--channels", 1000),
                    ("--subscribers", 10),
                    ("--rate", 1000),
                    ("--in-progress", 4000),
                    ("--outage", 5),
                ],
                [3, 10],
            ),
            Self::new(
                Workload::Presence,
                Load::Fixed,
                "clients come and go in their channels, while the server API is asked who is there",
                &[
                    ("--channels", 200),
                    ("--subscribers", 20),
                    ("--rate", 4000),
                    ("--presence-reads", 2000),
                ],
                [3, 15],
            ),
            // Each client takes a step every 5 seconds: it begins, renews twice and ends. The
            // window has all of them. The payload is as short as it can be, and stands for the name
            // that an app shows.
            Self::new(
                Workload::Activity,
                Load::Fixed,
                "some clients of each channel do something, and the others learn when they begin \
                 and end",
                &[
                    ("--channels", 1000),
                    ("--subscribers", 20),
                    ("--active", 5),
                    ("--rate", 1000),
                    ("--payload", 43),
                ],
                [5, 20],
            ),
        ];
        for scenario in others {
            scenarios.push(scenario.clone());
            scenarios.push(Self {
                nodes: 2,
                ..scenario
            });
        }
        if is_quick {
            scenarios.retain(|scenario| scenario.load != Load::Heavy);
            for scenario in &mut scenarios {
                scenario.set("--warm-up", 1);
                scenario.set("--seconds", 2);
                let changes: &[_] = match scenario.workload {
                    Workload::Idle => &[("--connections", 5000), ("--garbage-wait", 1)],
                    Workload::Recovery => &[("--channels", 200), ("--rate", 400), ("--outage", 1)],
                    Workload::Presence => &[("--channels", 50), ("--rate", 1000)],
                    // A step every half second.
                    Workload::Activity => &[("--channels", 50), ("--rate", 500)],
                    Workload::Connect
                    | Workload::Fanout
                    | Workload::Channels
                    | Workload::Publishers => &[],
                };
                for (name, value) in changes {
                    scenario.set(name, *value);
                }
            }
        }
        scenarios
    }

    /// The scenarios with messages, each with every load. The search for the highest rate begins
    /// at the heavy load.
    fn messages(nodes: usize) -> Vec<Self> {
        let is_one_node = nodes == 1;
        let kinds: [(_, _, &[_], _); 3] = [
            (
                Workload::Fanout,
                "one channel, messages through the server API",
                &[("--subscribers", 1000)],
                [200, if is_one_node { 1500 } else { 2500 }],
            ),
            (
                Workload::Channels,
                "many channels, messages through the server API",
                &[("--channels", 1000), ("--subscribers", 10)],
                [4000, 20_000],
            ),
            (
                Workload::Publishers,
                "many channels, whose subscribers publish the messages",
                &[("--channels", 100), ("--subscribers", 10)],
                [4000, if is_one_node { 140_000 } else { 60_000 }],
            ),
        ];
        let scenarios = kinds.map(|(workload, description, options, [light, heavy])| {
            let loads = [
                (Load::Light, light, [3, 15]),
                (Load::Heavy, heavy, [3, 15]),
                (Load::Highest, heavy, [2, 5]),
            ];
            loads.map(|(load, rate, times)| {
                let mut scenario = Self::new(workload, load, description, options, times);
                scenario.nodes = nodes;
                scenario.set("--rate", rate);
                if load == Load::Highest {
                    scenario.set("--patience", 2);
                }
                scenario
            })
        });
        scenarios.into_iter().flatten().collect()
    }

    fn new(
        workload: Workload,
        load: Load,
        description: &'static str,
        options: &[(&str, u64)],
        [warm_up, seconds]: [u64; 2],
    ) -> Self {
        let mut scenario = Self {
            workload,
            load,
            nodes: 1,
            encoding: Encoding::Json,
            description,
            options: Vec::new(),
        };
        let of_all = [
            ("--payload", 128),
            ("--warm-up", warm_up),
            ("--seconds", seconds),
        ];
        for (name, value) in of_all.iter().chain(options) {
            scenario.set(name, *value);
        }
        scenario
    }

    pub fn title(&self) -> String {
        let nodes = if self.nodes > 1 {
            ", two nodes with Redis"
        } else {
            ""
        };
        let load = match self.load {
            Load::Fixed => "",
            Load::Light => ", light load",
            Load::Heavy => ", heavy load",
            Load::Highest => ", highest rate",
        };
        let encoding = match self.encoding {
            Encoding::Json => "",
            Encoding::Protobuf => ", Protobuf",
        };
        format!("{}{nodes}{load}{encoding}", self.workload.name())
    }

    /// What readers of the documentation need to know about it, with all numbers.
    pub fn summary(&self) -> String {
        let number = |name| with_separators(self.option(name).unwrap_or_default() as f64, 0);
        let rate = match self.load {
            Load::Highest => "at the highest rate".to_owned(),
            _ => format!("{} messages per second", number("--rate")),
        };
        let channels = || {
            let (channels, subscribers) = (number("--channels"), number("--subscribers"));
            format!("{channels} channels with {subscribers} subscribers each")
        };
        match self.workload {
            Workload::Idle => format!(
                "{} idle connections, each with one subscription",
                number("--connections")
            ),
            Workload::Connect => "Connections that open, subscribe and close".to_owned(),
            Workload::Fanout => format!(
                "One channel with {} subscribers, {rate}",
                number("--subscribers")
            ),
            Workload::Channels => format!("{}, {rate}", channels()),
            Workload::Publishers => format!("{}, who publish the messages, {rate}", channels()),
            Workload::Recovery => format!(
                "{}, {rate}, and all clients come back after {} seconds",
                channels(),
                number("--outage")
            ),
            Workload::Presence => format!(
                "{}, {} of them come or go per second, and the server API is asked {} times",
                channels(),
                number("--rate"),
                number("--presence-reads")
            ),
            Workload::Activity => format!(
                "{}, {} of them active, {} steps per second",
                channels(),
                number("--active"),
                number("--rate")
            ),
        }
    }

    pub fn set(&mut self, name: &str, value: u64) {
        self.options.retain(|(existing, _)| existing != name);
        self.options.push((name.to_owned(), value));
    }

    pub fn rate(&self) -> Option<u64> {
        self.option("--rate")
    }

    fn option(&self, name: &str) -> Option<u64> {
        let mut options = self.options.iter();
        options
            .find(|(existing, _)| existing == name)
            .map(|(_, value)| *value)
    }

    /// The options on the command line of the load generator.
    pub fn arguments(&self) -> Vec<String> {
        let options = self.options.iter();
        options
            .flat_map(|(name, value)| [name.clone(), value.to_string()])
            .collect()
    }

    pub fn metrics(&self) -> Vec<Metric> {
        let (own, of_redis) = match self.workload {
            _ if self.load == Load::Highest => (HIGHEST_RATE, REDIS_AT_HIGHEST_RATE),
            Workload::Idle => (IDLE, REDIS),
            Workload::Connect => (CONNECT, REDIS),
            Workload::Fanout | Workload::Channels | Workload::Publishers => (MESSAGES, REDIS),
            Workload::Recovery => (RECOVERY, REDIS_IN_RECOVERY),
            Workload::Presence => (PRESENCE, REDIS),
            Workload::Activity => (ACTIVITY, REDIS),
        };
        let of_redis = if self.nodes > 1 { of_redis } else { &[] };
        [own, of_redis].concat()
    }
}

/// A number in the result of a run, or of a search for the highest rate.
#[derive(Clone, Copy)]
pub struct Metric {
    pub label: &'static str,
    pub unit: Unit,
    pub source: Source,
    pub place: Place,
}

#[derive(Clone, Copy)]
pub enum Source {
    /// What is measured, and the quantile.
    Latency(&'static str, &'static str),
    /// A JSON pointer.
    Number(&'static str),
    Computed(fn(&Value) -> Option<f64>),
}

/// Where a metric is shown besides the details of its scenario.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Details,
    Documentation,
    /// In the documentation too if something went wrong.
    DocumentationUnlessZero,
}

#[derive(Clone, Copy)]
pub enum Unit {
    Count,
    Bytes,
    Microseconds,
    /// A number with two decimals.
    Ratio,
    Percent,
}

impl Metric {
    pub const fn new(label: &'static str, unit: Unit, source: Source) -> Self {
        Self {
            label,
            unit,
            source,
            place: Place::Details,
        }
    }

    const fn latency(label: &'static str, kind: &'static str, quantile: &'static str) -> Self {
        Self::new(label, Unit::Microseconds, Source::Latency(kind, quantile))
    }

    const fn number(label: &'static str, unit: Unit, pointer: &'static str) -> Self {
        Self::new(label, unit, Source::Number(pointer))
    }

    const fn computed(label: &'static str, unit: Unit, compute: fn(&Value) -> Option<f64>) -> Self {
        Self::new(label, unit, Source::Computed(compute))
    }

    const fn documented(mut self) -> Self {
        self.place = Place::Documentation;
        self
    }

    const fn documented_unless_zero(mut self) -> Self {
        self.place = Place::DocumentationUnlessZero;
        self
    }

    pub fn read(&self, result: &Value) -> Option<f64> {
        match self.source {
            Source::Latency(kind, quantile) => latency(result, kind, quantile),
            Source::Number(pointer) => number(result, pointer),
            Source::Computed(compute) => compute(result),
        }
    }
}

const PROCESS_MEMORY: Metric = Metric::number(
    "Memory of the process",
    Unit::Bytes,
    "/server/memory_at_window_end/anon",
);

const CPUS_USED: Metric = Metric::computed("CPUs used", Unit::Ratio, cpus_used);

const LOST: Metric =
    Metric::number("Lost deliveries", Unit::Count, "/deliveries/lost").documented_unless_zero();

const DUPLICATED: Metric = Metric::number(
    "Duplicated deliveries",
    Unit::Count,
    "/deliveries/duplicated",
)
.documented_unless_zero();

const BUSIEST_THREAD: Metric = Metric::computed(
    "Busy time of the busiest generator thread",
    Unit::Percent,
    busiest_thread,
);

const MEMORY_OF_REDIS: Metric = Metric::number(
    "Memory of Redis",
    Unit::Bytes,
    "/redis/memory_at_window_end/anon",
);

const IDLE: &[Metric] = &[
    Metric::computed("Memory, for each", Unit::Bytes, |run| {
        let process = memory_per_connection(run, "anon")?;
        Some(process + system_memory_per_connection(run)?)
    })
    .documented(),
    Metric::number(
        "Memory of the process, for each",
        Unit::Bytes,
        "/server/memory_per_connection/anon",
    )
    .documented(),
    Metric::computed(
        "Memory of the system, for each",
        Unit::Bytes,
        system_memory_per_connection,
    )
    .documented(),
    Metric::computed("CPU time for each, per second", Unit::Microseconds, |run| {
        per_client(run, cpus_used(run)? * 1e6)
    })
    .documented(),
    CPUS_USED,
    Metric::number(
        "Pings in the window",
        Unit::Count,
        "/connections/pings_in_window",
    ),
];

const MESSAGES: &[Metric] = &[
    Metric::latency("Latency, median", "delivery", "p50").documented(),
    Metric::latency("Latency, 90th percentile", "delivery", "p90"),
    Metric::latency("Latency, 99th percentile", "delivery", "p99").documented(),
    Metric::latency("Latency, 99.9th percentile", "delivery", "p99_9").documented(),
    Metric::latency("Latency, highest", "delivery", "max"),
    CPUS_USED.documented(),
    Metric::number(
        "Deliveries per second",
        Unit::Count,
        "/deliveries/achieved_per_second",
    ),
    Metric::computed("Deliveries per CPU second", Unit::Count, per_cpu_second),
    PROCESS_MEMORY,
    LOST,
    DUPLICATED,
    Metric::latency(
        "Wait before sending, 99th percentile",
        "schedule_delay",
        "p99",
    ),
    BUSIEST_THREAD,
];

const REDIS: &[Metric] = &[
    Metric::computed("CPUs used by Redis", Unit::Ratio, cpus_used_by_redis).documented(),
    MEMORY_OF_REDIS,
];

const RECOVERY: &[Metric] = &[
    Metric::latency("Time until a client is back, median", "recovery", "p50").documented(),
    Metric::latency(
        "Time until a client is back, 99th percentile",
        "recovery",
        "p99",
    )
    .documented(),
    Metric::latency("Time until the last is back", "recovery", "max").documented(),
    Metric::computed("CPU time for each client", Unit::Microseconds, |run| {
        per_client(run, cpu_seconds(run)? * 1e6)
    })
    .documented(),
    Metric::number(
        "Highest memory of the process",
        Unit::Bytes,
        "/server/memory_peak/anon",
    )
    .documented(),
    Metric::computed("Highest memory with the system", Unit::Bytes, |run| {
        let peak = run.pointer("/server/memory_peak")?;
        Some(peak["anon"].as_f64()? + peak["sock"].as_f64()? + peak["kernel"].as_f64()?)
    }),
    Metric::number("Clients that recovered", Unit::Count, "/recovery/recovered"),
    Metric::number(
        "Clients that did not recover",
        Unit::Count,
        "/recovery/not_recovered",
    )
    .documented_unless_zero(),
    Metric::number(
        "Clients that did not come back",
        Unit::Count,
        "/recovery/absent",
    )
    .documented_unless_zero(),
    Metric::number(
        "Attempts that failed",
        Unit::Count,
        "/recovery/failed_attempts",
    )
    .documented_unless_zero(),
    LOST,
    DUPLICATED,
    BUSIEST_THREAD,
];

const REDIS_IN_RECOVERY: &[Metric] = &[
    Metric::computed(
        "CPU time of Redis for each client",
        Unit::Microseconds,
        |run| per_client(run, cpu_seconds_of(run, "redis")? * 1e6),
    )
    .documented(),
    MEMORY_OF_REDIS,
];

const PRESENCE: &[Metric] = &[
    Metric::latency("Latency of a change, median", "delivery", "p50").documented(),
    Metric::latency("Latency of a change, 99th percentile", "delivery", "p99").documented(),
    Metric::latency("Latency of `presence`, median", "presence", "p50").documented(),
    Metric::latency("Latency of `presence`, 99th percentile", "presence", "p99").documented(),
    Metric::latency(
        "Latency of `presence_stats`, median",
        "presence_stats",
        "p50",
    )
    .documented(),
    Metric::latency(
        "Latency of `presence_stats`, 99th percentile",
        "presence_stats",
        "p99",
    )
    .documented(),
    CPUS_USED.documented(),
    Metric::computed("Changes of subscriptions per second", Unit::Count, |run| {
        Some(number(run, "/deliveries/delivered")? / window_seconds(run)?)
    }),
    PROCESS_MEMORY,
    Metric::number("Changes without an answer", Unit::Count, "/deliveries/lost")
        .documented_unless_zero(),
    Metric::number(
        "Channels with a wrong presence",
        Unit::Count,
        "/channels_with_wrong_presence",
    )
    .documented_unless_zero(),
    BUSIEST_THREAD,
];

const ACTIVITY: &[Metric] = &[
    Metric::computed("Messages to a client per second", Unit::Ratio, |run| {
        let messages = number(run, "/connections/received_messages_in_window")?;
        per_client(run, messages / window_seconds(run)?)
    })
    .documented(),
    Metric::computed("Bytes to a client per second", Unit::Count, |run| {
        let bytes = number(run, "/connections/received_bytes_in_window")?;
        per_client(run, bytes / window_seconds(run)?)
    })
    .documented(),
    Metric::latency(
        "Time until others know that it began, median",
        "delivery",
        "p50",
    )
    .documented(),
    Metric::latency(
        "Time until others know that it began, 99th percentile",
        "delivery",
        "p99",
    )
    .documented(),
    CPUS_USED.documented(),
    PROCESS_MEMORY,
    Metric::number("Lost begins and ends", Unit::Count, "/deliveries/lost")
        .documented_unless_zero(),
    Metric::number("Duplicated ends", Unit::Count, "/deliveries/duplicated")
        .documented_unless_zero(),
    BUSIEST_THREAD,
];

const CONNECT: &[Metric] = &[
    Metric::number("Per second", Unit::Count, "/connections/per_second").documented(),
    Metric::computed("Per CPU second", Unit::Count, |run| {
        Some(number(run, "/connections/in_window")? / cpu_seconds(run)?)
    })
    .documented(),
    Metric::latency("Latency, median", "connect", "p50"),
    Metric::latency("Latency, 99th percentile", "connect", "p99").documented(),
    CPUS_USED,
    BUSIEST_THREAD,
];

/// Of a search instead of a run. A rate at which something is lost does not count as sustained.
const HIGHEST_RATE: &[Metric] = &[
    Metric::number("Messages per second", Unit::Count, "/highest_rate").documented(),
    Metric::number(
        "Deliveries per second",
        Unit::Count,
        "/best/deliveries/achieved_per_second",
    ),
    Metric::computed("Deliveries per CPU second", Unit::Count, |search| {
        per_cpu_second(&search["best"])
    })
    .documented(),
    Metric::number(
        "Latency at this rate, median",
        Unit::Microseconds,
        "/best/latency_microseconds/delivery/p50",
    )
    .documented(),
    Metric::number(
        "Latency at this rate, 99th percentile",
        Unit::Microseconds,
        "/best/latency_microseconds/delivery/p99",
    )
    .documented(),
    Metric::number(
        "Duplicated deliveries",
        Unit::Count,
        "/best/deliveries/duplicated",
    )
    .documented_unless_zero(),
];

const REDIS_AT_HIGHEST_RATE: &[Metric] =
    &[
        Metric::computed("CPUs used by Redis", Unit::Ratio, |search| {
            cpus_used_by_redis(&search["best"])
        })
        .documented(),
    ];

pub fn latency(run: &Value, kind: &str, quantile: &str) -> Option<f64> {
    run["latency_microseconds"][kind][quantile].as_f64()
}

/// Between 0 and 1.
pub fn busiest_thread(run: &Value) -> Option<f64> {
    let shares = run.pointer("/generator/thread_busy_shares")?.as_array()?;
    shares.iter().filter_map(Value::as_f64).reduce(f64::max)
}

fn number(result: &Value, pointer: &str) -> Option<f64> {
    result.pointer(pointer)?.as_f64()
}

fn per_cpu_second(run: &Value) -> Option<f64> {
    Some(number(run, "/deliveries/in_window")? / cpu_seconds(run)?)
}

fn cpus_used(run: &Value) -> Option<f64> {
    Some(cpu_seconds(run)? / window_seconds(run)?)
}

fn cpus_used_by_redis(run: &Value) -> Option<f64> {
    Some(cpu_seconds_of(run, "redis")? / window_seconds(run)?)
}

fn cpu_seconds(run: &Value) -> Option<f64> {
    cpu_seconds_of(run, "server")
}

fn cpu_seconds_of(run: &Value, part: &str) -> Option<f64> {
    number(&run[part], "/cpu_seconds/total").filter(|&seconds| seconds > 0.0)
}

fn window_seconds(run: &Value) -> Option<f64> {
    number(run, "/options/window_seconds")
}

fn per_client(run: &Value, value: f64) -> Option<f64> {
    Some(value / number(run, "/options/connections")?)
}

fn memory_per_connection(run: &Value, kind: &str) -> Option<f64> {
    run["server"]["memory_per_connection"][kind].as_f64()
}

fn system_memory_per_connection(run: &Value) -> Option<f64> {
    Some(memory_per_connection(run, "sock")? + memory_per_connection(run, "kernel")?)
}
