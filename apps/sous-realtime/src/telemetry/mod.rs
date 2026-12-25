//! JSON logs on standard output, and the optional export of traces, metrics and logs with
//! OpenTelemetry. The telemetry guide in sous-docs lists what is exported.
//!
//! Spans use the OpenTelemetry API directly, because spans of `tracing` would also appear in
//! the JSON logs.

mod export;
mod metrics;
#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, future::Future, sync::Arc, time::Instant};

use axum::{
    Router,
    extract::{MatchedPath, Request, State},
    http::Method,
    middleware::{Next, from_fn_with_state},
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

use crate::{config::TelemetryConfig, node::Node};
use export::Exporters;

const CRATE: &str = env!("CARGO_CRATE_NAME");

/// Seconds, as the semantic conventions ask for the duration of HTTP requests.
const REQUEST_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// Starts the logs on standard output and, when it is configured, the export. The export uses the
/// runtime in which this is called, and threads of its own.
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
    backend_duration: Histogram<f64>,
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
        let duration = |name, description| {
            meter
                .f64_histogram(name)
                .with_description(description)
                .with_unit("s")
                .with_boundaries(REQUEST_BUCKETS.to_vec())
                .build()
        };
        Self(Some(Arc::new(Pipeline {
            tracer: exports_traces.then(|| traces.tracer(CRATE)),
            request_duration: duration(
                "http.server.request.duration",
                "Duration of requests to the server API",
            ),
            backend_duration: duration(
                "sous_realtime.backend.duration",
                "Duration of requests to the backend",
            ),
            traces,
            metrics,
            logs,
        })))
    }

    /// Adds the numbers of the node to every export, also to the last one.
    pub fn observe(&self, node: &Arc<Node>) {
        if let Some(pipeline) = &self.0 {
            metrics::observe(&pipeline.metrics.meter(CRATE), node);
        }
    }

    /// Records a span and a metric for each request to one of the routes so far.
    pub fn record_requests<S>(&self, routes: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        match &self.0 {
            Some(pipeline) => {
                routes.route_layer(from_fn_with_state(Arc::clone(pipeline), record_request))
            }
            None => routes,
        }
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
        let Some(pipeline) = &self.0 else {
            return call.await;
        };
        let span = SpanBuilder::from_name(format!("backend {method}")).with_kind(SpanKind::Client);
        let context = pipeline.start_span(span, &Context::current());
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
        pipeline
            .backend_duration
            .record(started_at.elapsed().as_secs_f64(), &attributes);
        result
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

    /// Exports what sous-realtime itself logs. Messages of libraries may hold anything, and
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
async fn record_request(
    State(pipeline): State<Arc<Pipeline>>,
    route: MatchedPath,
    request: Request,
    next: Next,
) -> Response {
    let method = known_method(request.method());
    let mut attributes = vec![
        KeyValue::new("http.request.method", method.unwrap_or("_OTHER")),
        KeyValue::new("http.route", route.as_str().to_owned()),
        KeyValue::new("url.scheme", "http"),
    ];
    let parent = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
    let name = format!("{} {}", method.unwrap_or("HTTP"), route.as_str());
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

/// Strangers can send any word as the method, and each would be a series of its own.
fn known_method(method: &Method) -> Option<&'static str> {
    [
        "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
    ]
    .into_iter()
    .find(|known| method == known)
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
        .with_service_name("sous-realtime")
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
