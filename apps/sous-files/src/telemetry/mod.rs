//! The spans and metrics of the work of a node, next to those of its requests. The telemetry guide
//! in sous-docs lists what is exported.

mod export;
mod queues;
#[cfg(test)]
mod tests;

use std::{future::Future, sync::Arc, time::Instant};

use axum::Router;
use kitchen_telemetry::{TelemetryConfig, context_of, duration_histogram};
use opentelemetry::{
    KeyValue,
    context::FutureExt,
    metrics::{Histogram, Meter},
    trace::{SpanBuilder, SpanKind, Status, TraceContextExt},
};
use tracing::warn;
use tracing_subscriber::EnvFilter;

pub use kitchen_telemetry::current_traceparent;

use crate::{model::DeliveryScope, store::Store};
use export::APP;
use queues::QueueMetrics;

/// Seconds. A check may read a whole large file.
const WORK_BUCKETS: [f64; 12] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 15.0, 60.0, 300.0,
];

/// Starts the logs on standard output and, when it is configured, the export.
pub fn init(log_filter: EnvFilter, config: Option<TelemetryConfig>) -> anyhow::Result<Telemetry> {
    kitchen_telemetry::init(&APP, log_filter, config).map(Telemetry::new)
}

/// Background work that gets a span and a metric.
pub enum Work {
    Check,
    Job { kind: String },
    Delivery,
    Deletion,
}

/// How work ended, as one of the words in the telemetry guide. `Err` marks the span as failed.
pub type Outcome = Result<&'static str, &'static str>;

/// Records spans and metrics. The default one does nothing.
#[derive(Clone, Default)]
pub struct Telemetry {
    shared: kitchen_telemetry::Telemetry,
    /// `None` when telemetry is off.
    durations: Option<Arc<WorkDurations>>,
}

struct WorkDurations {
    check: Histogram<f64>,
    job: Histogram<f64>,
    delivery: Histogram<f64>,
    deletion: Histogram<f64>,
}

impl WorkDurations {
    fn new(meter: &Meter) -> Self {
        let duration =
            |name, description| duration_histogram(meter, name, description, &WORK_BUCKETS);
        Self {
            check: duration("sous_files.check.duration", "Duration of checks"),
            job: duration(
                "sous_files.job.duration",
                "Duration of single attempts to run a job",
            ),
            delivery: duration(
                "sous_files.delivery.try.duration",
                "Duration of single tries to deliver an event",
            ),
            deletion: duration(
                "sous_files.deletion.duration",
                "Duration of deletions of the files of an upload",
            ),
        }
    }
}

impl Telemetry {
    fn new(shared: kitchen_telemetry::Telemetry) -> Self {
        let durations = shared.meter().map(WorkDurations::new).map(Arc::new);
        Self { shared, durations }
    }

    /// Records a span and a metric for each request to one of the routes so far.
    pub fn record_requests<S>(&self, routes: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        self.shared.record_requests(routes)
    }

    /// Measures the work that waits for these buckets, and the deliveries that wait for a webhook.
    /// `None` when metrics are not exported.
    pub fn queue_metrics<'a>(
        &self,
        store: &Store,
        buckets: impl Iterator<Item = &'a String>,
        deliveries: DeliveryScope,
    ) -> Option<QueueMetrics> {
        let meter = self.shared.meter()?;
        let is_exported = self.shared.exports_metrics();
        is_exported.then(|| QueueMetrics::new(meter, store.clone(), buckets, deliveries))
    }

    /// Runs `work` in a span that continues the trace of the stored `traceparent`, and
    /// records how long it took.
    pub async fn record_work(
        self,
        kind: Work,
        traceparent: Option<String>,
        work: impl Future<Output = Outcome>,
    ) {
        let Some(durations) = self.durations else {
            let _ = work.await;
            return;
        };
        let mut attributes = Vec::new();
        let (name, span_kind, duration) = match kind {
            Work::Check => ("check", SpanKind::Internal, &durations.check),
            Work::Job { kind } => {
                attributes.push(KeyValue::new("kind", kind));
                ("job", SpanKind::Internal, &durations.job)
            }
            Work::Deletion => ("deletion", SpanKind::Internal, &durations.deletion),
            Work::Delivery => ("delivery", SpanKind::Client, &durations.delivery),
        };
        let span = SpanBuilder::from_name(name).with_kind(span_kind);
        let context = self.shared.start_span(span, &context_of(traceparent));

        let started_at = Instant::now();
        let outcome = work.with_context(context.clone()).await;
        let (Ok(word) | Err(word)) = outcome;
        attributes.push(KeyValue::new("outcome", word));
        duration.record(started_at.elapsed().as_secs_f64(), &attributes);
        context.span().set_attributes(attributes);
        if outcome.is_err() {
            context.span().set_status(Status::error(word));
        }
    }

    /// Exports what is left, for at most 5 seconds.
    pub async fn shutdown(self) {
        if !self.shared.shutdown().await {
            warn!("could not export the last telemetry");
        }
    }
}
