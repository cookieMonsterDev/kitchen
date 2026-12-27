use std::sync::Arc;

use axum::{Router, middleware::from_fn_with_state};
use opentelemetry::{
    Context, KeyValue,
    metrics::{Histogram, Meter, MeterProvider},
    trace::{SpanBuilder, TraceContextExt, TracerProvider},
};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::{
    Resource,
    logs::SdkLoggerProvider,
    metrics::SdkMeterProvider,
    resource::{EnvResourceDetector, TelemetryResourceDetector},
    trace::{SdkTracer, SdkTracerProvider},
};
use tokio::task::spawn_blocking;
use tracing::Subscriber;
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::{LevelFilter, Targets},
    fmt,
    layer::SubscriberExt,
    registry::LookupSpan,
    util::SubscriberInitExt,
};

use crate::{App, TelemetryConfig, export::Exporters, requests::record_request};

/// Seconds, as the semantic conventions ask for the duration of HTTP requests.
pub const REQUEST_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// Starts the logs on standard output and, when it is configured, the export. The export uses the
/// runtime in which this is called, and threads of its own.
pub fn init(
    app: &App,
    log_filter: EnvFilter,
    config: Option<TelemetryConfig>,
) -> anyhow::Result<Telemetry> {
    let telemetry = match config {
        Some(config) => Telemetry::new(app, Exporters::from_env(app, &config)?),
        None => Telemetry::default(),
    };
    tracing_subscriber::registry()
        .with(log_filter)
        .with(telemetry.log_layer())
        .with(fmt::layer().json().flatten_event(true))
        .init();
    Ok(telemetry)
}

/// A histogram of durations in seconds.
pub fn duration_histogram(
    meter: &Meter,
    name: &'static str,
    description: &'static str,
    buckets: &[f64],
) -> Histogram<f64> {
    meter
        .f64_histogram(name)
        .with_description(description)
        .with_unit("s")
        .with_boundaries(buckets.to_vec())
        .build()
}

/// Records spans and metrics. The default one does nothing.
#[derive(Clone, Default)]
pub struct Telemetry(Option<Arc<Pipeline>>);

pub struct Pipeline {
    traces: SdkTracerProvider,
    metrics: SdkMeterProvider,
    logs: SdkLoggerProvider,
    /// `None` when traces are not exported. The trace of the caller then passes through.
    tracer: Option<SdkTracer>,
    meter: Meter,
    exports_metrics: bool,
    pub request_duration: Histogram<f64>,
    crate_name: &'static str,
}

impl Telemetry {
    pub(crate) fn new(app: &App, exporters: Exporters) -> Self {
        let resource = resource(app);
        let exports_traces = exporters.traces.is_some();
        let mut traces = SdkTracerProvider::builder().with_resource(resource.clone());
        if let Some(exporter) = exporters.traces {
            traces = traces.with_batch_exporter(exporter);
        }
        let exports_metrics = exporters.metrics.is_some();
        let mut metrics = SdkMeterProvider::builder().with_resource(resource.clone());
        if let Some(exporter) = exporters.metrics {
            metrics = metrics.with_periodic_exporter(exporter);
        }
        let mut logs = SdkLoggerProvider::builder().with_resource(resource);
        if let Some(exporter) = exporters.logs {
            logs = logs.with_batch_exporter(exporter);
        }
        let (traces, metrics, logs) = (traces.build(), metrics.build(), logs.build());

        let meter = metrics.meter(app.crate_name);
        Self(Some(Arc::new(Pipeline {
            tracer: exports_traces.then(|| traces.tracer(app.crate_name)),
            request_duration: duration_histogram(
                &meter,
                "http.server.request.duration",
                app.request_description,
                &REQUEST_BUCKETS,
            ),
            meter,
            exports_metrics,
            traces,
            metrics,
            logs,
            crate_name: app.crate_name,
        })))
    }

    /// For the metrics of the app. `None` when telemetry is off.
    pub fn meter(&self) -> Option<&Meter> {
        self.0.as_ref().map(|pipeline| &pipeline.meter)
    }

    /// Whether anything reads the metrics. Without that, an app can save the work of measuring.
    pub fn exports_metrics(&self) -> bool {
        let pipeline = self.0.as_ref();
        pipeline.is_some_and(|pipeline| pipeline.exports_metrics)
    }

    /// Records a span and a metric for each request to one of the routes so far.
    ///
    /// A `method_not_allowed_fallback` that is set later replaces the one with this middleware, so
    /// its answers with status 405 are not recorded.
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

    /// Returns the context of a new span, or `parent` when traces are not exported. The span
    /// ends with the last clone of its context.
    pub fn start_span(&self, span: SpanBuilder, parent: &Context) -> Context {
        match &self.0 {
            Some(pipeline) => pipeline.start_span(|| span, parent),
            None => parent.clone(),
        }
    }

    /// Exports what is left, and returns whether that worked. The SDK gives each kind 5 seconds,
    /// all at the same time.
    #[must_use]
    pub async fn shutdown(self) -> bool {
        let Some(pipeline) = self.0 else {
            return true;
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
        results.iter().all(|result| matches!(result, Ok(Ok(()))))
    }

    /// Exports what the app itself logs. Messages of libraries may hold anything, and those about
    /// an export would cause the next one.
    pub(crate) fn log_layer<S>(&self) -> Option<impl Layer<S> + use<S>>
    where
        S: Subscriber + for<'span> LookupSpan<'span>,
    {
        let pipeline = self.0.as_ref()?;
        let own_messages = Targets::new().with_target(pipeline.crate_name, LevelFilter::TRACE);
        Some(OpenTelemetryTracingBridge::new(&pipeline.logs).with_filter(own_messages))
    }
}

impl Pipeline {
    /// Calls `span` only when traces are exported.
    pub fn start_span(&self, span: impl FnOnce() -> SpanBuilder, parent: &Context) -> Context {
        match &self.tracer {
            Some(tracer) => parent.with_span(span().start_with_context(tracer, parent)),
            None => parent.clone(),
        }
    }
}

fn resource(app: &App) -> Resource {
    let resource = Resource::builder_empty()
        .with_service_name(app.name)
        .with_attribute(KeyValue::new("service.version", app.version))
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
