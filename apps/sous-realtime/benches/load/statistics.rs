//! What a thread has counted, and how the results of all threads are combined.

use std::collections::BTreeMap;

use hdrhistogram::Histogram;
use serde_json::{Value, json};

/// Latencies in microseconds with three significant digits.
#[derive(Clone)]
pub struct Latencies(Histogram<u64>);

impl Latencies {
    const HIGHEST: u64 = 600_000_000;

    pub fn count(&self) -> u64 {
        self.0.len()
    }

    pub fn record(&mut self, nanoseconds: u64) {
        self.0.saturating_record(nanoseconds.div_ceil(1000));
    }

    fn summary(&self) -> Value {
        if self.0.is_empty() {
            return Value::Null;
        }
        json!({
            "count": self.0.len(),
            "p50": self.0.value_at_quantile(0.5),
            "p90": self.0.value_at_quantile(0.9),
            "p99": self.0.value_at_quantile(0.99),
            "p99_9": self.0.value_at_quantile(0.999),
            "max": self.0.max(),
        })
    }
}

impl Default for Latencies {
    fn default() -> Self {
        Self(Histogram::new_with_bounds(1, Self::HIGHEST, 3).expect("the bounds are valid"))
    }
}

/// The messages that a subscriber has received, by their number within the channel. Messages
/// that different connections publish can overtake each other, so a gap alone is not a loss.
#[derive(Default)]
pub struct Received(Vec<u64>);

impl Received {
    pub fn with_capacity(messages: u64) -> Self {
        Self(vec![0; messages.div_ceil(64) as usize])
    }

    /// Returns whether it is new.
    #[inline]
    pub fn insert(&mut self, number: u64) -> bool {
        let (word, bit) = ((number / 64) as usize, 1 << (number % 64));
        if word >= self.0.len() {
            self.0.resize(word + 1, 0);
        }
        let is_new = self.0[word] & bit == 0;
        self.0[word] |= bit;
        is_new
    }
}

/// "Measured" messages are those that were due in the measured window, whenever they arrive.
/// What is "in the window" happened then, also with messages of the warm-up.
///
/// A delivery is what a message or another action causes at one client: that it gets the message,
/// that it learns what somebody does, or that its own command is answered. The end of an activity
/// does not tell when it was due, so all of them count, also those of the warm-up.
#[derive(Default)]
pub struct Statistics {
    pub measured_sent: u64,
    pub refused: u64,
    /// The deliveries that the measured messages should cause.
    pub expected: u64,
    pub measured_delivered: u64,
    pub duplicated: u64,
    /// Publications of a channel to which the connection is not subscribed.
    pub misrouted: u64,
    pub deliveries_in_window: u64,
    pub pings_in_window: u64,
    /// Without pings.
    pub received_messages: u64,
    pub received_bytes: u64,
    pub connects_in_window: u64,
    /// Attempts to come back after the outage that failed.
    pub failed_returns: u64,
    /// Clients that came back and were told that they have missed something for good.
    pub not_recovered: u64,
    pub delivery_latency: Latencies,
    /// From sending a request to the server API to its answer.
    pub publish_latency: Latencies,
    /// From opening the socket to the answer to `subscribe`.
    pub connect_latency: Latencies,
    /// How long after they were due the measured messages were sent.
    pub schedule_delay: Latencies,
    /// From the end of the outage until a client has everything that it had missed.
    pub recovery_latency: Latencies,
    pub presence_latency: Latencies,
    pub presence_stats_latency: Latencies,
    pub problems: BTreeMap<String, u64>,
    /// The share of the window in which each thread had something to do.
    pub thread_busy_shares: Vec<f64>,
}

impl Statistics {
    const MOST_PROBLEMS: usize = 50;

    pub fn note_problem(&mut self, problem: String) {
        if self.problems.len() < Self::MOST_PROBLEMS || self.problems.contains_key(&problem) {
            *self.problems.entry(problem).or_default() += 1;
        }
    }

    pub fn merge(&mut self, other: Self) {
        self.measured_sent += other.measured_sent;
        self.refused += other.refused;
        self.expected += other.expected;
        self.measured_delivered += other.measured_delivered;
        self.duplicated += other.duplicated;
        self.misrouted += other.misrouted;
        self.deliveries_in_window += other.deliveries_in_window;
        self.pings_in_window += other.pings_in_window;
        self.received_messages += other.received_messages;
        self.received_bytes += other.received_bytes;
        self.connects_in_window += other.connects_in_window;
        self.failed_returns += other.failed_returns;
        self.not_recovered += other.not_recovered;
        for (all, one) in [
            (&mut self.delivery_latency, other.delivery_latency),
            (&mut self.publish_latency, other.publish_latency),
            (&mut self.connect_latency, other.connect_latency),
            (&mut self.schedule_delay, other.schedule_delay),
            (&mut self.recovery_latency, other.recovery_latency),
            (&mut self.presence_latency, other.presence_latency),
            (
                &mut self.presence_stats_latency,
                other.presence_stats_latency,
            ),
        ] {
            all.0.add(one.0).expect("the bounds are the same");
        }
        for (problem, count) in other.problems {
            *self.problems.entry(problem).or_default() += count;
        }
        self.thread_busy_shares.extend(other.thread_busy_shares);
    }

    pub fn latencies(&self) -> Value {
        json!({
            "delivery": self.delivery_latency.summary(),
            "publish": self.publish_latency.summary(),
            "connect": self.connect_latency.summary(),
            "schedule_delay": self.schedule_delay.summary(),
            "recovery": self.recovery_latency.summary(),
            "presence": self.presence_latency.summary(),
            "presence_stats": self.presence_stats_latency.summary(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_latencies_of_threads() {
        let mut all = Statistics::default();
        for thread in 0..4 {
            let mut one = Statistics::default();
            for value in 1..=250 {
                one.delivery_latency.record((thread * 250 + value) * 1000);
            }
            all.merge(one);
        }
        let summary = all.delivery_latency.summary();
        assert_eq!(summary["count"], 1000);
        for (name, expected) in [("p50", 500), ("p90", 900), ("p99", 990), ("max", 1000)] {
            let value = summary[name].as_u64().unwrap();
            assert!(value.abs_diff(expected) <= 1, "{name} is {value}");
        }
        assert_eq!(all.latencies()["connect"], Value::Null);
    }

    #[test]
    fn knows_which_messages_are_new() {
        let mut received = Received::with_capacity(10);
        for number in [0, 3, 1, 63, 64, 1000] {
            assert!(received.insert(number));
            assert!(!received.insert(number));
        }
        assert!(received.insert(2));
    }

    #[test]
    fn counts_equal_problems_together() {
        let mut statistics = Statistics::default();
        for number in 0..200 {
            statistics.note_problem("same".to_owned());
            statistics.note_problem(format!("problem {number}"));
        }
        assert_eq!(statistics.problems["same"], 200);
        assert_eq!(statistics.problems.len(), Statistics::MOST_PROBLEMS);
    }
}
