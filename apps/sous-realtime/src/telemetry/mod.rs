//! The spans and metrics of calls to the backend and the numbers of the node, next to those of
//! requests. The telemetry guide in sous-docs lists what is exported.

mod export;
mod metrics;
#[cfg(test)]
mod tests;

use std::{future::Future, sync::Arc, time::Instant};

use axum::Router;
use kitchen_telemetry::{REQUEST_BUCKETS, TelemetryConfig, duration_histogram};
use opentelemetry::{
    Context, KeyValue,
    context::FutureExt,
    metrics::Histogram,
    trace::{SpanBuilder, SpanKind, Status, TraceContextExt},
};
use tracing::warn;
use tracing_subscriber::EnvFilter;

pub use kitchen_telemetry::current_traceparent;

use crate::node::Node;
use export::APP;

/// Starts the logs on standard output and, when it is configured, the export. The export uses the
/// runtime in which this is called, which has nothing to do with clients, and threads of its own.
pub fn init(log_filter: EnvFilter, config: Option<TelemetryConfig>) -> anyhow::Result<Telemetry> {
    kitchen_telemetry::init(&APP, log_filter, config).map(Telemetry::new)
}

/// Records spans and metrics. The default one does nothing.
#[derive(Clone, Default)]
pub struct Telemetry {
    shared: kitchen_telemetry::Telemetry,
    /// `None` when telemetry is off.
    backend_duration: Option<Histogram<f64>>,
}

impl Telemetry {
    fn new(shared: kitchen_telemetry::Telemetry) -> Self {
        let backend_duration = shared.meter().map(|meter| {
            duration_histogram(
                meter,
                "sous_realtime.backend.duration",
                "Duration of requests to the backend",
                &REQUEST_BUCKETS,
            )
        });
        Self {
            shared,
            backend_duration,
        }
    }

    /// Adds the numbers of the node to every export, also to the last one.
    pub fn observe(&self, node: &Arc<Node>) {
        if let Some(meter) = self.shared.meter() {
            metrics::observe(meter, node);
        }
    }

    /// Records a span and a metric for each request to one of the routes so far.
    pub fn record_requests<S>(&self, routes: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        self.shared.record_requests(routes)
    }

    /// Runs a call to the backend in a span, and records how long it took. During the call,
    /// [`current_traceparent`] returns what the backend needs to continue the trace.
    ///
    /// `Err` counts as a failure, so it should not stand for a decision of the backend.
    pub async fn record_backend_call<T, E>(
        &self,
        method: &'static str,
        call: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let Some(backend_duration) = &self.backend_duration else {
            return call.await;
        };
        let span = SpanBuilder::from_name(format!("backend {method}")).with_kind(SpanKind::Client);
        let context = self.shared.start_span(span, &Context::current());
        let started_at = Instant::now();
        let result = call.with_context(context.clone()).await;
        let mut outcome = "answered";
        if result.is_err() {
            context.span().set_status(Status::error(""));
            outcome = "failed";
        }
        let attributes = [
            KeyValue::new("method", method),
            KeyValue::new("outcome", outcome),
        ];
        backend_duration.record(started_at.elapsed().as_secs_f64(), &attributes);
        result
    }

    /// Exports what is left, for at most 5 seconds.
    pub async fn shutdown(self) {
        if !self.shared.shutdown().await {
            warn!("could not export the last telemetry");
        }
    }
}
