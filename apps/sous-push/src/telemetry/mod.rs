//! The spans and metrics of a node. The telemetry guide in sous-docs lists what is exported.

mod export;
mod metrics;
mod targets;
#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;

use axum::Router;
use kitchen_telemetry::TelemetryConfig;
use tracing::warn;
use tracing_subscriber::EnvFilter;

use export::APP;

pub use metrics::{Buffer, CommitKind, Metrics, QueueKind};

/// Starts the logs on standard output and, when it is configured, the export.
pub fn init(log_filter: EnvFilter, config: Option<TelemetryConfig>) -> anyhow::Result<Telemetry> {
    kitchen_telemetry::init(&APP, log_filter, config).map(Telemetry::new)
}

/// Records spans and metrics. The default one does nothing.
#[derive(Clone, Default)]
pub struct Telemetry {
    shared: kitchen_telemetry::Telemetry,
    metrics: Metrics,
}

impl Telemetry {
    fn new(shared: kitchen_telemetry::Telemetry) -> Self {
        let metrics = Metrics::new(shared.clone());
        Self { shared, metrics }
    }

    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// Records a span and a metric for each request to one of the routes so far.
    pub fn record_requests<S>(&self, routes: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        self.shared.record_requests(routes)
    }

    /// Exports what is left, for at most 5 seconds.
    pub async fn shutdown(self) {
        if !self.shared.shutdown().await {
            warn!("could not export the last telemetry");
        }
    }
}
