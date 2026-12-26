//! JSON logs on standard output, and the optional export of traces, metrics and logs with
//! OpenTelemetry. The spans and metrics of an app itself are in the app.
//!
//! Spans use the OpenTelemetry API directly, because spans of `tracing` would also appear in
//! the JSON logs.
//!
//! This crate logs nothing itself. It tells the app what went wrong, because filters and the export
//! know the messages of the app by the name of its crate.

mod config;
mod export;
mod pipeline;
mod requests;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;
mod traceparent;

pub use config::TelemetryConfig;
pub use export::ExportFailure;
pub use pipeline::{REQUEST_BUCKETS, Telemetry, duration_histogram, init};
pub use traceparent::{context_of, current_traceparent};

/// What differs between the apps.
pub struct App {
    /// The name of the service, unless `OTEL_SERVICE_NAME` has another one.
    pub name: &'static str,
    pub version: &'static str,
    /// The name of the tracer and the meter. Only log messages from this crate are exported.
    pub crate_name: &'static str,
    /// Describes the metric `http.server.request.duration`.
    pub request_description: &'static str,
    /// Logs that telemetry was not exported, at most every 5 minutes for each kind.
    pub log_failure: fn(ExportFailure),
}
