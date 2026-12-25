//! What is measured, and how the results are read.

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct Scenario {
    /// The name that the load generator knows.
    pub name: &'static str,
    pub load: Load,
    /// More than one share their messages through Redis.
    pub nodes: usize,
    pub description: &'static str,
    /// Options of the load generator with a number.
    pub options: Vec<(String, u64)>,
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
}

impl Scenario {
    pub fn all(is_quick: bool) -> Vec<Self> {
        // The window of `idle` has two pings to each connection.
        let mut scenarios = vec![
            Self::new(
                "idle",
                Load::Fixed,
                "each connection is subscribed to a channel of its own, and only pings are sent",
                &[("--connections", 20_000)],
                [10, 50],
            ),
            Self::new(
                "connect",
                Load::Fixed,
                "connections open, subscribe and close, as fast as the server allows",
                &[("--in-progress", 64), ("--channels", 1000)],
                [3, 15],
            ),
        ];
        for (nodes, load, rates) in [
            (1, Load::Light, [200, 4000, 4000]),
            (1, Load::Heavy, [1500, 20_000, 140_000]),
            (2, Load::Light, [200, 4000, 4000]),
            (2, Load::Heavy, [2500, 20_000, 60_000]),
        ] {
            scenarios.extend(Self::messages(load, rates).map(|one| one.with_nodes(nodes)));
        }
        let recovery = Self::new(
            "recovery",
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
        );
        scenarios.push(recovery.clone());
        scenarios.push(recovery.with_nodes(2));
        scenarios.push(Self::new(
            "presence",
            Load::Fixed,
            "clients come and go in their channels, while the server API is asked who is there",
            &[
                ("--channels", 200),
                ("--subscribers", 20),
                ("--rate", 4000),
                ("--presence-reads", 2000),
            ],
            [3, 15],
        ));
        // Each client takes a step every 5 seconds: it begins, renews twice and ends. The window
        // has all of them.
        scenarios.push(Self::new(
            "activity",
            Load::Fixed,
            "some clients of each channel type, and the others learn when they begin and end",
            &[
                ("--channels", 1000),
                ("--subscribers", 20),
                ("--active", 5),
                ("--rate", 1000),
            ],
            [5, 20],
        ));
        if is_quick {
            scenarios.retain(|scenario| scenario.load != Load::Heavy);
            for scenario in &mut scenarios {
                scenario.set("--warm-up", 1);
                scenario.set("--seconds", 2);
                let changes: &[_] = match scenario.name {
                    "idle" => &[("--connections", 5000), ("--garbage-wait", 1)],
                    "recovery" => &[("--channels", 200), ("--rate", 400), ("--outage", 1)],
                    "presence" => &[("--channels", 50), ("--rate", 1000)],
                    // A step every half second.
                    "activity" => &[("--channels", 50), ("--rate", 500)],
                    _ => &[],
                };
                for (name, value) in changes {
                    scenario.set(name, *value);
                }
            }
        }
        scenarios
    }

    fn messages(load: Load, [fanout, channels, publishers]: [u64; 3]) -> [Self; 3] {
        [
            Self::new(
                "fanout",
                load,
                "one channel, messages through the server API",
                &[("--subscribers", 1000), ("--rate", fanout)],
                [3, 15],
            ),
            Self::new(
                "channels",
                load,
                "many channels, messages through the server API",
                &[
                    ("--channels", 1000),
                    ("--subscribers", 10),
                    ("--rate", channels),
                ],
                [3, 15],
            ),
            Self::new(
                "publishers",
                load,
                "many channels, whose subscribers publish the messages",
                &[
                    ("--channels", 100),
                    ("--subscribers", 10),
                    ("--rate", publishers),
                ],
                [3, 15],
            ),
        ]
    }

    fn with_nodes(self, nodes: usize) -> Self {
        Self { nodes, ..self }
    }

    fn new(
        name: &'static str,
        load: Load,
        description: &'static str,
        options: &[(&str, u64)],
        [warm_up, seconds]: [u64; 2],
    ) -> Self {
        let times = [("--warm-up", warm_up), ("--seconds", seconds)];
        let options = options.iter().chain(&times);
        Self {
            name,
            load,
            nodes: 1,
            description,
            options: options
                .map(|(name, value)| ((*name).to_owned(), *value))
                .collect(),
        }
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
        };
        format!("{}{nodes}{load}", self.name)
    }

    pub fn set(&mut self, name: &str, value: u64) {
        self.options.retain(|(existing, _)| existing != name);
        self.options.push((name.to_owned(), value));
    }

    pub fn rate(&self) -> Option<u64> {
        let mut options = self.options.iter();
        options
            .find(|(name, _)| name == "--rate")
            .map(|(_, rate)| *rate)
    }

    pub fn arguments(&self) -> Vec<String> {
        let options = self.options.iter();
        let options = options.flat_map(|(name, value)| [name.clone(), value.to_string()]);
        std::iter::once(self.name.to_owned())
            .chain(options)
            .collect()
    }

    /// Bytes of data in each message. That of an activity is as short as it can be, and stands for
    /// the name that an app shows.
    pub fn payload(&self, usual: u64) -> u64 {
        if self.name == "activity" { 43 } else { usual }
    }

    pub fn metrics(&self) -> Vec<Metric> {
        let (own, of_redis) = match self.name {
            "idle" => (IDLE, &[][..]),
            "connect" => (CONNECT, &[][..]),
            "recovery" => (RECOVERY, REDIS_IN_RECOVERY),
            "presence" => (PRESENCE, &[][..]),
            "activity" => (ACTIVITY, &[][..]),
            _ => (MESSAGES, REDIS),
        };
        let of_redis = if self.nodes > 1 { of_redis } else { &[] };
        [own, of_redis].concat()
    }
}

#[derive(Clone, Copy)]
pub struct Metric {
    pub label: &'static str,
    pub unit: Unit,
    pub read: fn(&Value) -> Option<f64>,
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

const fn metric(label: &'static str, unit: Unit, read: fn(&Value) -> Option<f64>) -> Metric {
    Metric { label, unit, read }
}

const PROCESS_MEMORY: Metric = metric("Memory of the process", Unit::Bytes, |run| {
    run.pointer("/server/memory_at_window_end/anon")?.as_f64()
});

const BUSIEST_THREAD: Metric = metric(
    "Busy time of the busiest generator thread",
    Unit::Percent,
    busiest_thread,
);

const IDLE: &[Metric] = &[
    metric("Memory per connection", Unit::Bytes, |run| {
        let process = memory_per_connection(run, "anon")?;
        let sockets = memory_per_connection(run, "sock")?;
        Some(process + sockets + memory_per_connection(run, "kernel")?)
    }),
    metric("… of the process", Unit::Bytes, |run| {
        memory_per_connection(run, "anon")
    }),
    metric("… of the kernel", Unit::Bytes, |run| {
        let sockets = memory_per_connection(run, "sock")?;
        Some(sockets + memory_per_connection(run, "kernel")?)
    }),
    metric("CPU cores used", Unit::Ratio, cpu_cores),
    metric(
        "CPU time per connection and second (µs)",
        Unit::Ratio,
        |run| per_client(run, cpu_cores(run)? * 1e6),
    ),
    metric("Pings in the window", Unit::Count, |run| {
        run.pointer("/connections/pings_in_window")?.as_f64()
    }),
];

const MESSAGES: &[Metric] = &[
    metric("Deliveries per second", Unit::Count, |run| {
        run.pointer("/deliveries/achieved_per_second")?.as_f64()
    }),
    metric("Deliveries per CPU second", Unit::Count, per_cpu_second),
    metric("CPU cores used", Unit::Ratio, cpu_cores),
    metric("Latency p50", Unit::Microseconds, |run| {
        latency(run, "delivery", "p50")
    }),
    metric("Latency p90", Unit::Microseconds, |run| {
        latency(run, "delivery", "p90")
    }),
    metric("Latency p99", Unit::Microseconds, |run| {
        latency(run, "delivery", "p99")
    }),
    metric("Latency p99.9", Unit::Microseconds, |run| {
        latency(run, "delivery", "p99_9")
    }),
    metric("Latency max", Unit::Microseconds, |run| {
        latency(run, "delivery", "max")
    }),
    PROCESS_MEMORY,
    metric("Lost deliveries", Unit::Count, lost),
    metric("Duplicated deliveries", Unit::Count, duplicated),
    metric("Wait before sending, p99", Unit::Microseconds, |run| {
        latency(run, "schedule_delay", "p99")
    }),
    BUSIEST_THREAD,
];

const REDIS: &[Metric] = &[
    metric("CPU cores used by Redis", Unit::Ratio, |run| {
        Some(cpu_seconds_of(run, "redis")? / window_seconds(run)?)
    }),
    metric("Memory of Redis", Unit::Bytes, memory_of_redis),
];

const RECOVERY: &[Metric] = &[
    metric("Clients that recovered", Unit::Count, |run| {
        run.pointer("/recovery/recovered")?.as_f64()
    }),
    metric("Clients that did not recover", Unit::Count, |run| {
        run.pointer("/recovery/not_recovered")?.as_f64()
    }),
    metric("Clients that did not come back", Unit::Count, |run| {
        run.pointer("/recovery/absent")?.as_f64()
    }),
    metric("Attempts that failed", Unit::Count, |run| {
        run.pointer("/recovery/failed_attempts")?.as_f64()
    }),
    metric(
        "Time until a client is back, p50",
        Unit::Microseconds,
        |run| latency(run, "recovery", "p50"),
    ),
    metric(
        "Time until a client is back, p99",
        Unit::Microseconds,
        |run| latency(run, "recovery", "p99"),
    ),
    metric("Time until the last is back", Unit::Microseconds, |run| {
        latency(run, "recovery", "max")
    }),
    metric("CPU time per client (µs)", Unit::Ratio, |run| {
        per_client(run, cpu_seconds(run)? * 1e6)
    }),
    metric("Highest memory of the process", Unit::Bytes, |run| {
        run.pointer("/server/memory_peak/anon")?.as_f64()
    }),
    metric("Highest memory with the kernel", Unit::Bytes, |run| {
        let peak = run.pointer("/server/memory_peak")?;
        Some(peak["anon"].as_f64()? + peak["sock"].as_f64()? + peak["kernel"].as_f64()?)
    }),
    metric("Lost deliveries", Unit::Count, lost),
    metric("Duplicated deliveries", Unit::Count, duplicated),
    BUSIEST_THREAD,
];

const REDIS_IN_RECOVERY: &[Metric] = &[
    metric("CPU time of Redis per client (µs)", Unit::Ratio, |run| {
        per_client(run, cpu_seconds_of(run, "redis")? * 1e6)
    }),
    metric("Memory of Redis", Unit::Bytes, memory_of_redis),
];

const PRESENCE: &[Metric] = &[
    metric("Changes of subscriptions per second", Unit::Count, |run| {
        Some(run.pointer("/deliveries/delivered")?.as_f64()? / window_seconds(run)?)
    }),
    metric("CPU cores used", Unit::Ratio, cpu_cores),
    metric("Latency of a change, p50", Unit::Microseconds, |run| {
        latency(run, "delivery", "p50")
    }),
    metric("Latency of a change, p99", Unit::Microseconds, |run| {
        latency(run, "delivery", "p99")
    }),
    metric("Latency of `presence`, p50", Unit::Microseconds, |run| {
        latency(run, "presence", "p50")
    }),
    metric("Latency of `presence`, p99", Unit::Microseconds, |run| {
        latency(run, "presence", "p99")
    }),
    metric(
        "Latency of `presence_stats`, p50",
        Unit::Microseconds,
        |run| latency(run, "presence_stats", "p50"),
    ),
    metric(
        "Latency of `presence_stats`, p99",
        Unit::Microseconds,
        |run| latency(run, "presence_stats", "p99"),
    ),
    PROCESS_MEMORY,
    metric("Changes without an answer", Unit::Count, lost),
    metric("Channels with a wrong presence", Unit::Count, |run| {
        run["channels_with_wrong_presence"].as_f64()
    }),
    BUSIEST_THREAD,
];

const ACTIVITY: &[Metric] = &[
    metric("Messages to a client per second", Unit::Ratio, |run| {
        let messages = run.pointer("/connections/received_messages_in_window")?;
        per_client(run, messages.as_f64()? / window_seconds(run)?)
    }),
    metric("Bytes to a client per second", Unit::Ratio, |run| {
        let bytes = run.pointer("/connections/received_bytes_in_window")?;
        per_client(run, bytes.as_f64()? / window_seconds(run)?)
    }),
    metric("CPU cores used", Unit::Ratio, cpu_cores),
    metric("Latency of a begin, p50", Unit::Microseconds, |run| {
        latency(run, "delivery", "p50")
    }),
    metric("Latency of a begin, p99", Unit::Microseconds, |run| {
        latency(run, "delivery", "p99")
    }),
    PROCESS_MEMORY,
    metric("Lost begins and ends", Unit::Count, lost),
    metric("Duplicated ends", Unit::Count, duplicated),
    BUSIEST_THREAD,
];

const CONNECT: &[Metric] = &[
    metric("Connections per second", Unit::Count, |run| {
        run.pointer("/connections/per_second")?.as_f64()
    }),
    metric("Connections per CPU second", Unit::Count, |run| {
        let connections = run.pointer("/connections/in_window")?.as_f64()?;
        Some(connections / cpu_seconds(run)?)
    }),
    metric("CPU cores used", Unit::Ratio, cpu_cores),
    metric("Latency p50", Unit::Microseconds, |run| {
        latency(run, "connect", "p50")
    }),
    metric("Latency p99", Unit::Microseconds, |run| {
        latency(run, "connect", "p99")
    }),
    BUSIEST_THREAD,
];

/// Of a search instead of a run.
pub const HIGHEST_RATE: &[Metric] = &[
    metric("Highest rate, messages per second", Unit::Count, |search| {
        search["highest_rate"].as_f64()
    }),
    metric("Deliveries per second", Unit::Count, |search| {
        search
            .pointer("/best/deliveries/achieved_per_second")?
            .as_f64()
    }),
    metric("Deliveries per CPU second", Unit::Count, |search| {
        per_cpu_second(&search["best"])
    }),
    metric("Latency p50", Unit::Microseconds, |search| {
        latency(&search["best"], "delivery", "p50")
    }),
    metric("Latency p99", Unit::Microseconds, |search| {
        latency(&search["best"], "delivery", "p99")
    }),
];

pub fn latency(run: &Value, kind: &str, quantile: &str) -> Option<f64> {
    run["latency_microseconds"][kind][quantile].as_f64()
}

/// Between 0 and 1.
pub fn busiest_thread(run: &Value) -> Option<f64> {
    let shares = run.pointer("/generator/thread_busy_shares")?.as_array()?;
    shares.iter().filter_map(Value::as_f64).reduce(f64::max)
}

pub fn per_cpu_second(run: &Value) -> Option<f64> {
    let deliveries = run.pointer("/deliveries/in_window")?.as_f64()?;
    Some(deliveries / cpu_seconds(run)?)
}

pub fn cpu_cores(run: &Value) -> Option<f64> {
    Some(cpu_seconds(run)? / window_seconds(run)?)
}

fn cpu_seconds(run: &Value) -> Option<f64> {
    cpu_seconds_of(run, "server")
}

fn cpu_seconds_of(run: &Value, part: &str) -> Option<f64> {
    let seconds = run[part].pointer("/cpu_seconds/total")?.as_f64()?;
    (seconds > 0.0).then_some(seconds)
}

fn window_seconds(run: &Value) -> Option<f64> {
    run.pointer("/options/window_seconds")?.as_f64()
}

fn per_client(run: &Value, value: f64) -> Option<f64> {
    Some(value / run.pointer("/options/connections")?.as_f64()?)
}

fn lost(run: &Value) -> Option<f64> {
    run.pointer("/deliveries/lost")?.as_f64()
}

fn duplicated(run: &Value) -> Option<f64> {
    run.pointer("/deliveries/duplicated")?.as_f64()
}

fn memory_of_redis(run: &Value) -> Option<f64> {
    run.pointer("/redis/memory_at_window_end/anon")?.as_f64()
}

fn memory_per_connection(run: &Value, kind: &str) -> Option<f64> {
    run["server"]["memory_per_connection"][kind].as_f64()
}
