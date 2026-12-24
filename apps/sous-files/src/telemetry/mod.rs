//! JSON logs on standard output, and the optional export of traces, metrics and logs with
//! OpenTelemetry. The telemetry guide in sous-docs lists what is exported.
//!
//! Spans use the OpenTelemetry API directly, because spans of `tracing` would also appear in
//! the JSON logs.

mod export;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, future::Future, sync::Arc, time::Instant};

use axum::{
    extract::{MatchedPath, Request, State},
    middleware::Next,
    response::Response,
};
use opentelemetry::{
    Context, KeyValue,
    context::FutureExt,
    metrics::{Histogram, MeterProvider},
    propagation::TextMapPropagator,
    trace::{SpanBuilder, SpanKind, Status, TraceContextExt, TracerProvider},
};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::{
    Resource,
    logs::SdkLoggerProvider,
    metrics::SdkMeterProvider,
    propagation::TraceContextPropagator,
    resource::{EnvResourceDetector, TelemetryResourceDetector},
    trace::{SdkTracer, SdkTracerProvider},
};
use tokio::task::spawn_blocking;
use tracing::{Subscriber, warn};
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::{LevelFilter, Targets},
    fmt,
    layer::SubscriberExt,
    registry::LookupSpan,
    util::SubscriberInitExt,
};

use crate::config::TelemetryConfig;
use export::Exporters;

const CRATE: &str = env!("CARGO_CRATE_NAME");

/// Seconds, as the semantic conventions ask for `http.server.request.duration`.
const REQUEST_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// Seconds. A check may read a whole large file.
const WORK_BUCKETS: [f64; 12] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 15.0, 60.0, 300.0,
];

/// Starts the logs on standard output and, when it is configured, the export.
pub fn init(log_filter: EnvFilter, config: Option<TelemetryConfig>) -> anyhow::Result<Telemetry> {
    let telemetry = match config {
        Some(config) => Telemetry::new(Exporters::from_env(&config)?),
        None => Telemetry::default(),
    };
    tracing_subscriber::registry()
        .with(log_filter)
        .with(telemetry.log_layer())
        .with(fmt::layer().json().flatten_event(true))
        .init();
    Ok(telemetry)
}

/// Background work that gets a span and a metric.
pub enum Work {
    Check,
    Job { kind: String },
    Delivery,
}

/// How work ended, as one of the words in the telemetry guide. `Err` marks the span as failed.
pub type Outcome = Result<&'static str, &'static str>;

/// Records spans and metrics. The default one does nothing.
#[derive(Clone, Default)]
pub struct Telemetry(Option<Arc<Pipeline>>);

struct Pipeline {
    traces: SdkTracerProvider,
    metrics: SdkMeterProvider,
    logs: SdkLoggerProvider,
    /// `None` when traces are not exported. The trace of the caller then passes through.
    tracer: Option<SdkTracer>,
    request_duration: Histogram<f64>,
    check_duration: Histogram<f64>,
    job_duration: Histogram<f64>,
    delivery_duration: Histogram<f64>,
}

impl Telemetry {
    fn new(exporters: Exporters) -> Self {
        let resource = resource();
        let exports_traces = exporters.traces.is_some();
        let mut traces = SdkTracerProvider::builder().with_resource(resource.clone());
        if let Some(exporter) = exporters.traces {
            traces = traces.with_batch_exporter(exporter);
        }
        let mut metrics = SdkMeterProvider::builder().with_resource(resource.clone());
        if let Some(exporter) = exporters.metrics {
            metrics = metrics.with_periodic_exporter(exporter);
        }
        let mut logs = SdkLoggerProvider::builder().with_resource(resource);
        if let Some(exporter) = exporters.logs {
            logs = logs.with_batch_exporter(exporter);
        }
        let (traces, metrics, logs) = (traces.build(), metrics.build(), logs.build());

        let meter = metrics.meter(CRATE);
        let duration = |name, description, buckets: &[f64]| {
            meter
                .f64_histogram(name)
                .with_description(description)
                .with_unit("s")
                .with_boundaries(buckets.to_vec())
                .build()
        };
        Self(Some(Arc::new(Pipeline {
            tracer: exports_traces.then(|| traces.tracer(CRATE)),
            request_duration: duration(
                "http.server.request.duration",
                "Duration of API requests",
                &REQUEST_BUCKETS,
            ),
            check_duration: duration(
                "sous_files.check.duration",
                "Duration of checks",
                &WORK_BUCKETS,
            ),
            job_duration: duration(
                "sous_files.job.duration",
                "Duration of single attempts to run a job",
                &WORK_BUCKETS,
            ),
            delivery_duration: duration(
                "sous_files.delivery.try.duration",
                "Duration of single tries to deliver an event",
                &WORK_BUCKETS,
            ),
            traces,
            metrics,
            logs,
        })))
    }

    /// Runs `work` in a span that continues the trace of the stored `traceparent`, and
    /// records how long it took.
    pub async fn record_work(
        self,
        kind: Work,
        traceparent: Option<String>,
        work: impl Future<Output = Outcome>,
    ) {
        let Some(pipeline) = self.0 else {
            let _ = work.await;
            return;
        };
        let mut attributes = Vec::new();
        let (name, span_kind, duration) = match kind {
            Work::Check => ("check", SpanKind::Internal, &pipeline.check_duration),
            Work::Job { kind } => {
                attributes.push(KeyValue::new("kind", kind));
                ("job", SpanKind::Internal, &pipeline.job_duration)
            }
            Work::Delivery => ("delivery", SpanKind::Client, &pipeline.delivery_duration),
        };
        let carrier: HashMap<_, _> = traceparent
            .map(|value| ("traceparent".to_owned(), value))
            .into_iter()
            .collect();
        let parent = TraceContextPropagator::new().extract(&carrier);
        let span = SpanBuilder::from_name(name).with_kind(span_kind);
        let context = pipeline.start_span(span, &parent);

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

    /// Exports what is left. The SDK gives each kind 5 seconds, all at the same time.
    pub async fn shutdown(self) {
        let Some(pipeline) = self.0 else {
            return;
        };
        let (traces, metrics, logs) = (
            pipeline.traces.clone(),
            pipeline.metrics.clone(),
            pipeline.logs.clone(),
        );
        // These calls block until the last export has ended, and it needs this runtime.
        let results: [_; 3] = tokio::join!(
            spawn_blocking(move || traces.shutdown()),
            spawn_blocking(move || metrics.shutdown()),
            spawn_blocking(move || logs.shutdown()),
        )
        .into();
        if !results.iter().all(|result| matches!(result, Ok(Ok(())))) {
            warn!("could not export the last telemetry");
        }
    }

    /// Exports what sous-files itself logs. Messages of libraries may hold anything, and
    /// those about an export would cause the next one.
    fn log_layer<S>(&self) -> Option<impl Layer<S> + use<S>>
    where
        S: Subscriber + for<'span> LookupSpan<'span>,
    {
        let pipeline = self.0.as_ref()?;
        let own_messages = Targets::new().with_target(CRATE, LevelFilter::TRACE);
        Some(OpenTelemetryTracingBridge::new(&pipeline.logs).with_filter(own_messages))
    }
}

impl Pipeline {
    /// Returns the context of a new span, or `parent` when traces are not exported. The span
    /// ends with the last clone of its context.
    fn start_span(&self, span: SpanBuilder, parent: &Context) -> Context {
        match &self.tracer {
            Some(tracer) => parent.with_span(span.start_with_context(tracer, parent)),
            None => parent.clone(),
        }
    }
}

/// Middleware that continues the trace of the caller. It names the route and never the path,
/// which can hold anything.
pub async fn record_request(
    State(telemetry): State<Telemetry>,
    route: MatchedPath,
    request: Request,
    next: Next,
) -> Response {
    let Some(pipeline) = &telemetry.0 else {
        return next.run(request).await;
    };
    let mut attributes = vec![
        KeyValue::new("http.request.method", request.method().to_string()),
        KeyValue::new("http.route", route.as_str().to_owned()),
        KeyValue::new("url.scheme", "http"),
    ];
    let parent = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
    let name = format!("{} {}", request.method(), route.as_str());
    let span = SpanBuilder::from_name(name)
        .with_kind(SpanKind::Server)
        .with_attributes(attributes.clone());
    let context = pipeline.start_span(span, &parent);

    let started_at = Instant::now();
    let response = next.run(request).with_context(context.clone()).await;
    let status = response.status();
    let attribute = KeyValue::new("http.response.status_code", i64::from(status.as_u16()));
    context.span().set_attribute(attribute.clone());
    if status.is_server_error() {
        context.span().set_status(Status::error(""));
    }
    attributes.push(attribute);
    pipeline
        .request_duration
        .record(started_at.elapsed().as_secs_f64(), &attributes);
    response
}

/// The current span as a `traceparent`, for work that continues its trace elsewhere. `None`
/// when telemetry is off.
pub fn current_traceparent() -> Option<String> {
    let mut carrier = HashMap::new();
    TraceContextPropagator::new().inject(&mut carrier);
    carrier.remove("traceparent")
}

fn resource() -> Resource {
    let resource = Resource::builder_empty()
        .with_service_name("sous-files")
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .with_detectors(&[
            Box::new(TelemetryResourceDetector),
            Box::new(EnvResourceDetector::new()),
        ]);
    // The detector for this variable has a default of its own, which would win over ours.
    match std::env::var("OTEL_SERVICE_NAME") {
        Ok(name) if !name.is_empty() => resource.with_service_name(name).build(),
        _ => resource.build(),
    }
}
