//! What is measured on a node. The instruments read what its shards have counted only when metrics
//! are exported, so the delivery of messages does not wait for them.

use std::{collections::BTreeMap, sync::Arc};

use opentelemetry::{
    KeyValue,
    metrics::{AsyncInstrument, Meter},
};

use crate::node::{Counter, CountersBy, Node, Stats};

/// Measures the node until the meter's provider is shut down.
pub fn observe(meter: &Meter, node: &Arc<Node>) {
    let level = |name, unit, description, read: fn(&Node) -> i64| {
        let node = Arc::clone(node);
        meter
            .i64_observable_up_down_counter(name)
            .with_unit(unit)
            .with_description(description)
            .with_callback(move |level| level.observe(read(&node), &[]))
            .build();
    };
    level(
        "sous_realtime.connection.count",
        "{connection}",
        "Open connections",
        |node| node.connections().into(),
    );
    level(
        "sous_realtime.user.count",
        "{user}",
        "Users with a connection",
        |node| node.users.len().into(),
    );
    level(
        "sous_realtime.subscription.count",
        "{subscription}",
        "Subscriptions of all connections",
        |node| node.subscriptions().into(),
    );
    level(
        "sous_realtime.channel.count",
        "{channel}",
        "Channels with subscribers",
        |node| node.channels.len().into(),
    );
    level(
        "sous_realtime.shard.queue.size",
        "By",
        "Messages that shards have not passed on yet",
        |node| node.waiting_bytes() as i64,
    );

    let gauge = |name, unit, description, read: fn(&Node) -> u64| {
        let node = Arc::clone(node);
        meter
            .u64_observable_gauge(name)
            .with_unit(unit)
            .with_description(description)
            .with_callback(move |gauge| gauge.observe(read(&node), &[]))
            .build();
    };
    gauge(
        "sous_realtime.node.congested",
        "1",
        "1 while the node holds back whoever brings messages, else 0",
        |node| node.is_congested().into(),
    );
    if node.config.redis.is_some() {
        gauge(
            "sous_realtime.redis.up",
            "1",
            "1 while the node is connected to Redis, else 0",
            |node| node.is_ready().into(),
        );
    }

    let counter = |name, unit, description, read: fn(&Node, &dyn AsyncInstrument<u64>)| {
        let node = Arc::clone(node);
        meter
            .u64_observable_counter(name)
            .with_unit(unit)
            .with_description(description)
            .with_callback(move |counter| read(&node, counter))
            .build();
    };
    counter(
        "sous_realtime.client.messages",
        "{message}",
        "Messages from clients, and replies and pushes to them",
        |node, counter| {
            observe_directions(
                counter,
                sum(node, |stats| &stats.received_messages),
                sum(node, |stats| &stats.sent_messages),
            );
        },
    );
    counter(
        "sous_realtime.client.io",
        "By",
        "Size of the messages from and to clients",
        |node, counter| {
            observe_directions(
                counter,
                sum(node, |stats| &stats.received_bytes),
                sum(node, |stats| &stats.sent_bytes),
            );
        },
    );
    counter(
        "sous_realtime.commands",
        "{command}",
        "Commands of clients",
        |node, counter| {
            for (method, count) in sum_by(node, |stats| &stats.commands) {
                counter.observe(count, &[KeyValue::new("method", method)]);
            }
        },
    );
    counter(
        "sous_realtime.command.errors",
        "{error}",
        "Commands that failed",
        |node, counter| {
            for (code, count) in sum_by(node, |stats| &stats.errors) {
                counter.observe(count, &[KeyValue::new("code", code.to_string())]);
            }
        },
    );
    counter(
        "sous_realtime.disconnects",
        "{disconnect}",
        "Connections that the server ended",
        |node, counter| {
            for (code, count) in sum_by(node, |stats| &stats.disconnects) {
                counter.observe(count, &[KeyValue::new("code", code.to_string())]);
            }
        },
    );
    if node.config.redis.is_some() {
        counter(
            "sous_realtime.redis.interruptions",
            "{interruption}",
            "Connections to Redis that were interrupted",
            |node, counter| counter.observe(node.redis_interruptions(), &[]),
        );
    }
    if node.webhooks.is_some() {
        counter(
            "sous_realtime.webhook.events",
            "{event}",
            "Events that were sent to the backend",
            |node, counter| {
                if let Some(webhooks) = &node.webhooks {
                    observe_outcomes(
                        counter,
                        [
                            ("delivered", webhooks.delivered.get()),
                            ("failed", webhooks.failed.get()),
                        ],
                    );
                }
            },
        );
    }
    counter(
        "sous_realtime.recoveries",
        "{recovery}",
        "Clients that came back to a channel and asked for what they had missed",
        |node, counter| {
            observe_outcomes(
                counter,
                [
                    ("recovered", sum(node, |stats| &stats.recovered)),
                    ("not_recovered", sum(node, |stats| &stats.not_recovered)),
                ],
            );
        },
    );
}

fn observe_directions(counter: &dyn AsyncInstrument<u64>, received: u64, sent: u64) {
    for (direction, amount) in [("receive", received), ("transmit", sent)] {
        counter.observe(amount, &[KeyValue::new("network.io.direction", direction)]);
    }
}

fn observe_outcomes(counter: &dyn AsyncInstrument<u64>, counts: [(&'static str, u64); 2]) {
    for (outcome, count) in counts {
        counter.observe(count, &[KeyValue::new("outcome", outcome)]);
    }
}

/// Adds the counters of all shards, because of two values for the same attributes only the last
/// would be exported.
fn sum(node: &Node, counter: fn(&Stats) -> &Counter) -> u64 {
    node.stats().map(|stats| counter(stats).get()).sum()
}

/// Like [`sum`], for each key.
fn sum_by<K: Copy + Ord>(node: &Node, counters: fn(&Stats) -> &CountersBy<K>) -> BTreeMap<K, u64> {
    let mut sums = BTreeMap::new();
    for (key, count) in node.stats().flat_map(|stats| counters(stats).get()) {
        *sums.entry(key).or_default() += count;
    }
    sums
}
