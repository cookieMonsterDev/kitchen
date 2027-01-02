//! The metrics of the work of a node. No attribute names a user, a device, a token or the host of an
//! endpoint.

use std::{
    collections::HashSet,
    sync::{Arc, RwLock},
    time::Duration,
};

use kitchen_telemetry::duration_histogram;
use opentelemetry::{
    Context, KeyValue,
    metrics::{Counter, Gauge, Histogram, Meter},
    trace::{SpanBuilder, SpanKind},
};

use super::targets::{Targets, of_provider};
use crate::{
    locks,
    model::{Lane, ProviderKind, Status},
    providers::TargetKey,
    reason::Reason,
    transport::ConnectionState,
};

/// Seconds. A push takes some milliseconds, and nothing waits longer than 30 seconds for an answer.
const DURATION_BUCKETS: [f64; 14] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// No transaction has more than 1,000 rows of one kind.
const ROW_BUCKETS: [f64; 9] = [1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0];

/// Records metrics, and starts the spans of background work. The default one does nothing.
///
/// Counts on the way of a message come once for each batch, so telemetry costs per batch and not per
/// message.
#[derive(Clone, Default)]
pub struct Metrics {
    /// `None` when metrics are not exported.
    instruments: Option<Arc<Instruments>>,
    shared: kitchen_telemetry::Telemetry,
}

struct Instruments {
    names: Names,
    targets: Targets,
    messages_accepted: Counter<u64>,
    deliveries_finished: Counter<u64>,
    queue_duration: Histogram<f64>,
    provider_requests: Histogram<f64>,
    connections_closed: Counter<u64>,
    throttled: Counter<u64>,
    devices_removed: Counter<u64>,
    devices_registered: Counter<u64>,
    queue_size: Gauge<u64>,
    queue_oldest_age: Gauge<u64>,
    memory: Gauge<u64>,
    commit_duration: Histogram<f64>,
    commit_rows: Histogram<u64>,
    webhook_requests: Histogram<f64>,
    webhook_events: Counter<u64>,
    campaign_devices: Counter<u64>,
    campaign_running: Gauge<u64>,
    socket_connections: Gauge<u64>,
    leases_lost: Counter<u64>,
    clock_difference: Gauge<f64>,
}

/// Names from the configuration, shared so that an attribute does not copy one each time.
#[derive(Default)]
struct Names(RwLock<HashSet<Arc<str>>>);

/// What a commit was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitKind {
    Accept,
    Record,
    Take,
    Other,
}

/// What uses the memory of a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Buffer {
    Requests,
    Intake,
    InFlight,
    Events,
}

/// A table with rows that are due at some time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueKind {
    OpenMessages,
    Waiting,
    Events,
}

/// Defines methods that do nothing when metrics are off.
macro_rules! records {
    ($instruments:ident; $(
        $(#[$doc:meta])*
        fn $name:ident($($argument:ident: $kind:ty),*) $body:block
    )*) => {
        impl Metrics { $(
            $(#[$doc])*
            pub fn $name(&self, $($argument: $kind),*) {
                if let Some($instruments) = &self.instruments $body
            }
        )* }
    };
}

records! {
    instruments;

    fn messages_accepted(app: &str, lane: Lane, count: u64) {
        let attributes = [instruments.names.app(app), of_lane(lane)];
        instruments.messages_accepted.add(count, &attributes);
    }

    fn deliveries_finished(
        app: &str,
        provider: Option<ProviderKind>,
        status: Status,
        reason: Option<Reason>,
        count: u64
    ) {
        let app = instruments.names.app(app);
        let status = KeyValue::new("status", status.name());
        let counter = &instruments.deliveries_finished;
        match (provider.map(of_provider), reason.map(of_reason)) {
            (None, None) => counter.add(count, &[app, status]),
            (None, Some(reason)) => counter.add(count, &[app, reason, status]),
            (Some(provider), None) => counter.add(count, &[app, provider, status]),
            (Some(provider), Some(reason)) => counter.add(count, &[app, provider, reason, status]),
        }
    }

    /// From the time when a delivery was due to its first request.
    fn waited(lane: Lane, duration: Duration) {
        instruments.queue_duration.record(duration.as_secs_f64(), &[of_lane(lane)]);
    }

    /// `outcome` is accepted, later, gone, failed, refused or no_answer.
    fn provider_answered(provider: ProviderKind, outcome: &'static str, duration: Duration) {
        let attributes = [of_outcome(outcome), of_provider(provider)];
        instruments.provider_requests.record(duration.as_secs_f64(), &attributes);
    }

    fn connections(target: &TargetKey, state: ConnectionState) {
        instruments.targets.set_connections(target, state);
    }

    fn connection_closed(target: &TargetKey, reason: &'static str) {
        let app = instruments.names.app(&target.app);
        let reason = KeyValue::new("reason", reason);
        let attributes = [app, of_provider(target.provider), reason];
        instruments.connections_closed.add(1, &attributes);
    }

    fn throttled(target: &TargetKey, reason: Reason) {
        let app = instruments.names.app(&target.app);
        let attributes = [app, of_provider(target.provider), of_reason(reason)];
        instruments.throttled.add(1, &attributes);
    }

    /// `None` when it goes on.
    fn paused(target: &TargetKey, reason: Option<Reason>) {
        instruments.targets.set_pause(target, reason);
    }

    fn devices_removed(app: &str, provider: ProviderKind, reason: Reason, count: u64) {
        let app = instruments.names.app(app);
        let attributes = [app, of_provider(provider), of_reason(reason)];
        instruments.devices_removed.add(count, &attributes);
    }

    fn devices_registered(app: &str, provider: ProviderKind, count: u64) {
        let attributes = [instruments.names.app(app), of_provider(provider)];
        instruments.devices_registered.add(count, &attributes);
    }

    fn queue(queue: QueueKind, lane: Lane, size: u64, oldest: Duration) {
        let attributes = [of_lane(lane), KeyValue::new("queue", queue.name())];
        instruments.queue_size.record(size, &attributes);
        instruments.queue_oldest_age.record(oldest.as_secs(), &attributes);
    }

    fn memory(buffer: Buffer, bytes: usize) {
        let attributes = [KeyValue::new("buffer", buffer.name())];
        instruments.memory.record(bytes as u64, &attributes);
    }

    fn committed(kind: CommitKind, duration: Duration, rows: usize) {
        let attributes = [KeyValue::new("kind", kind.name())];
        instruments.commit_duration.record(duration.as_secs_f64(), &attributes);
        instruments.commit_rows.record(rows as u64, &attributes);
    }

    /// `outcome` is delivered, later or failed.
    fn webhook_answered(webhook: &str, outcome: &'static str, events: u32, duration: Duration) {
        let webhook = KeyValue::new("webhook", instruments.names.get(webhook));
        let attributes = [of_outcome(outcome), webhook];
        instruments.webhook_requests.record(duration.as_secs_f64(), &attributes);
        instruments.webhook_events.add(events.into(), &attributes);
    }

    fn campaign_devices(app: &str, count: u64) {
        instruments.campaign_devices.add(count, &[instruments.names.app(app)]);
    }

    fn campaign_running(app: &str, count: u64) {
        instruments.campaign_running.record(count, &[instruments.names.app(app)]);
    }

    fn socket_connections(app: &str, count: u64) {
        instruments.socket_connections.record(count, &[instruments.names.app(app)]);
    }

    fn lease_lost() {
        instruments.leases_lost.add(1, &[]);
    }

    fn clock_difference(seconds: f64) {
        instruments.clock_difference.record(seconds, &[]);
    }
}

impl Metrics {
    pub(super) fn new(shared: kitchen_telemetry::Telemetry) -> Self {
        let meter = shared.meter().filter(|_| shared.exports_metrics());
        Self {
            instruments: meter.map(Instruments::new).map(Arc::new),
            shared,
        }
    }

    /// Starts a trace with one span, which ends with the last clone of the context. Without an export
    /// of traces, the context is empty.
    pub fn span(&self, name: &'static str, kind: SpanKind) -> Context {
        let span = SpanBuilder::from_name(name).with_kind(kind);
        self.shared.start_span(span, &Context::new())
    }
}

impl Instruments {
    fn new(meter: &Meter) -> Self {
        let duration =
            |name, description| duration_histogram(meter, name, description, &DURATION_BUCKETS);
        let counter = |name, unit, description| {
            let counter = meter.u64_counter(name).with_unit(unit);
            counter.with_description(description).build()
        };
        let gauge = |name, unit, description| {
            let gauge = meter.u64_gauge(name).with_unit(unit);
            gauge.with_description(description).build()
        };
        Self {
            names: Names::default(),
            targets: Targets::observed_by(meter),
            messages_accepted: counter(
                "sous_push.message.accepted",
                "{message}",
                "Messages that were stored for sending",
            ),
            deliveries_finished: counter(
                "sous_push.delivery.finished",
                "{delivery}",
                "Deliveries that have ended",
            ),
            queue_duration: duration(
                "sous_push.delivery.queue.duration",
                "Time from when a delivery was due until its first request",
            ),
            provider_requests: duration(
                "sous_push.provider.request.duration",
                "Duration of requests to providers",
            ),
            connections_closed: counter(
                "sous_push.provider.connection.closed",
                "{connection}",
                "Connections to a provider that ended",
            ),
            throttled: counter(
                "sous_push.provider.throttled",
                "{time}",
                "How often a provider asked for a pause, and the seconds in which the limit of the configuration held deliveries back",
            ),
            devices_removed: counter(
                "sous_push.device.removed",
                "{device}",
                "Devices that were removed",
            ),
            devices_registered: counter(
                "sous_push.device.registered",
                "{device}",
                "Registrations of devices",
            ),
            queue_size: gauge(
                "sous_push.queue.size",
                "{item}",
                "Work that waits in the database without a node",
            ),
            queue_oldest_age: gauge(
                "sous_push.queue.oldest.age",
                "s",
                "How long the oldest of this work has been due",
            ),
            memory: gauge(
                "sous_push.memory.used",
                "By",
                "Memory that a buffer of the node holds",
            ),
            commit_duration: duration(
                "sous_push.store.commit.duration",
                "Duration of transactions that write",
            ),
            commit_rows: meter
                .u64_histogram("sous_push.store.commit.rows")
                .with_description("Rows of transactions that write")
                .with_unit("{row}")
                .with_boundaries(ROW_BUCKETS.to_vec())
                .build(),
            webhook_requests: duration(
                "sous_push.webhook.request.duration",
                "Duration of requests to webhooks",
            ),
            webhook_events: counter(
                "sous_push.webhook.events",
                "{event}",
                "Events in requests to webhooks. Each try counts",
            ),
            campaign_devices: counter(
                "sous_push.campaign.devices",
                "{device}",
                "Devices fed into campaign batches",
            ),
            campaign_running: gauge(
                "sous_push.campaign.running",
                "{campaign}",
                "Campaigns currently running for an app",
            ),
            socket_connections: gauge(
                "sous_push.socket.connections",
                "{connection}",
                "Open direct WebSocket connections on this node",
            ),
            leases_lost: counter(
                "sous_push.lease.lost",
                "{lease}",
                "Leases that the node could not renew in time",
            ),
            clock_difference: meter
                .f64_gauge("sous_push.clock.difference")
                .with_unit("s")
                .with_description("Difference between the clocks of the node and the database")
                .build(),
        }
    }
}

impl Names {
    fn app(&self, name: &str) -> KeyValue {
        KeyValue::new("app", self.get(name))
    }

    fn get(&self, name: &str) -> Arc<str> {
        let known = locks::read(&self.0).get(name).cloned();
        known.unwrap_or_else(|| {
            let name: Arc<str> = name.into();
            locks::write(&self.0).insert(Arc::clone(&name));
            name
        })
    }
}

impl CommitKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Record => "record",
            Self::Take => "take",
            Self::Other => "other",
        }
    }
}

impl Buffer {
    fn name(self) -> &'static str {
        match self {
            Self::Requests => "requests",
            Self::Intake => "intake",
            Self::InFlight => "in_flight",
            Self::Events => "events",
        }
    }
}

impl QueueKind {
    fn name(self) -> &'static str {
        match self {
            Self::OpenMessages => "open",
            Self::Waiting => "waiting",
            Self::Events => "events",
        }
    }
}

fn of_lane(lane: Lane) -> KeyValue {
    KeyValue::new("lane", lane.name())
}

fn of_outcome(outcome: &'static str) -> KeyValue {
    KeyValue::new("outcome", outcome)
}

fn of_reason(reason: Reason) -> KeyValue {
    KeyValue::new("reason", reason.code())
}
