//! What is measured, and how the results are read.

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct Scenario {
    /// The name that the load generator knows.
    pub name: &'static str,
    pub load: Load,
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
        for (load, rates) in [
            (Load::Light, [200, 4000, 4000]),
            (Load::Heavy, [1500, 20_000, 140_000]),
        ] {
            let [fanout, channels, publishers] = rates;
            scenarios.push(Self::new(
                "fanout",
                load,
                "one channel, messages through the server API",
                &[("--subscribers", 1000), ("--rate", fanout)],
                [3, 15],
            ));
            scenarios.push(Self::new(
                "channels",
                load,
                "many channels, messages through the server API",
                &[
                    ("--channels", 1000),
                    ("--subscribers", 10),
                    ("--rate", channels),
                ],
                [3, 15],
            ));
            scenarios.push(Self::new(
                "publishers",
                load,
                "many channels, whose subscribers publish the messages",
                &[
                    ("--channels", 100),
                    ("--subscribers", 10),
                    ("--rate", publishers),
                ],
                [3, 15],
            ));
        }
        if is_quick {
            scenarios.retain(|scenario| scenario.load != Load::Heavy);
            for scenario in &mut scenarios {
                scenario.set("--warm-up", 1);
                scenario.set("--seconds", 2);
                if scenario.name == "idle" {
                    scenario.set("--connections", 5000);
                    scenario.set("--garbage-wait", 1);
                }
            }
        }
        scenarios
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
            description,
            options: options
                .map(|(name, value)| ((*name).to_owned(), *value))
                .collect(),
        }
    }

    pub fn title(&self) -> String {
        match self.load {
            Load::Fixed => self.name.to_owned(),
            Load::Light => format!("{}, light load", self.name),
            Load::Heavy => format!("{}, heavy load", self.name),
        }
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

    pub fn metrics(&self) -> &'static [Metric] {
        match self.name {
            "idle" => IDLE,
            "connect" => CONNECT,
            _ => MESSAGES,
        }
    }
}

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
        |run| {
            let connections = run.pointer("/options/connections")?.as_f64()?;
            Some(cpu_cores(run)? * 1e6 / connections)
        },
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
    metric("Memory of the process", Unit::Bytes, |run| {
        run.pointer("/server/memory_at_window_end/anon")?.as_f64()
    }),
    metric("Lost deliveries", Unit::Count, |run| {
        run.pointer("/deliveries/lost")?.as_f64()
    }),
    metric("Duplicated deliveries", Unit::Count, |run| {
        run.pointer("/deliveries/duplicated")?.as_f64()
    }),
    metric("Wait before sending, p99", Unit::Microseconds, |run| {
        latency(run, "schedule_delay", "p99")
    }),
    metric(
        "Busy time of the busiest generator thread",
        Unit::Percent,
        busiest_thread,
    ),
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
    metric(
        "Busy time of the busiest generator thread",
        Unit::Percent,
        busiest_thread,
    ),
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
    Some(cpu_seconds(run)? / run.pointer("/options/window_seconds")?.as_f64()?)
}

fn cpu_seconds(run: &Value) -> Option<f64> {
    let seconds = run.pointer("/server/cpu_seconds/total")?.as_f64()?;
    (seconds > 0.0).then_some(seconds)
}

fn memory_per_connection(run: &Value, kind: &str) -> Option<f64> {
    run["server"]["memory_per_connection"][kind].as_f64()
}
