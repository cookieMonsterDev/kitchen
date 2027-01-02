//! For the tests of apps: the logs of a thread, a server for requests, and a local collector.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
    routing::post,
};
use kitchen_config::Secret;
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{KeyValue, any_value::Value},
    metrics::v1::{NumberDataPoint, metric::Data, number_data_point},
    trace::v1::Span,
};
use prost::Message;
use tokio::net::TcpListener;
use tracing::{
    Dispatch,
    subscriber::{DefaultGuard, NoSubscriber},
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    App, Telemetry, TelemetryConfig,
    export::{Connection, Exporters},
};

/// Hands `subscriber` what this thread logs, until the result is dropped.
///
/// The second subscriber wants nothing, but must exist. If there is only one, `tracing` asks the
/// first thread that reaches a log statement whether somebody wants the message. In another test
/// nobody does, and `tracing` then skips the statement everywhere.
fn collect_logs(subscriber: impl SubscriberInitExt) -> (DefaultGuard, Dispatch) {
    let second = Dispatch::new(NoSubscriber::default());
    (subscriber.set_default(), second)
}

/// Exports what this thread logs, until the result is dropped. There is no log filter, so only the
/// export itself holds back what libraries log.
pub fn export_logs(telemetry: &Telemetry) -> (DefaultGuard, Dispatch) {
    collect_logs(tracing_subscriber::registry().with(telemetry.log_layer()))
}

/// What this thread logs, as text.
#[derive(Clone, Default)]
pub struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(text)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Collects it until the guards are dropped.
    pub fn collect() -> (Self, (DefaultGuard, Dispatch)) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone());
        (logs, collect_logs(subscriber))
    }

    /// Takes the lines so far.
    pub fn lines(&self) -> Vec<String> {
        let text = std::mem::take(&mut *self.0.lock().unwrap());
        let text = String::from_utf8(text).unwrap();
        text.lines().map(str::to_owned).collect()
    }
}

/// Serves `router` on this machine, and returns its URL.
pub async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url_of(&listener);
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

/// The URL of a server on this machine.
pub fn url_of(listener: &TcpListener) -> String {
    format!("http://{}", listener.local_addr().unwrap())
}

/// Exports everything to a collector at this URL, with the header `x-token: collector-token`.
pub(crate) fn telemetry_to(app: &App, url: &str) -> Telemetry {
    Telemetry::new(app, exporters_to(app, url, &config_with_token()))
}

fn config_with_token() -> TelemetryConfig {
    TelemetryConfig {
        headers: vec![("x-token".to_owned(), Secret::new("collector-token"))],
    }
}

pub(crate) fn exporters_to(app: &App, url: &str, config: &TelemetryConfig) -> Exporters {
    let connection = Connection::new(app, config).unwrap();
    Exporters {
        traces: connection
            .apply("traces", SpanExporter::builder().with_http())
            .with_endpoint(format!("{url}/v1/traces"))
            .build()
            .ok(),
        metrics: connection
            .apply("metrics", MetricExporter::builder().with_http())
            .with_endpoint(format!("{url}/v1/metrics"))
            .build()
            .ok(),
        logs: connection
            .apply("logs", LogExporter::builder().with_http())
            .with_endpoint(format!("{url}/v1/logs"))
            .build()
            .ok(),
    }
}

/// The span as others name it to continue its trace.
pub fn traceparent_of(span: &Span) -> String {
    let hex = |id: &[u8]| -> String { id.iter().map(|byte| format!("{byte:02x}")).collect() };
    format!("00-{}-{}-01", hex(&span.trace_id), hex(&span.span_id))
}

type Requests = Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>;

/// Keeps what is exported to it.
pub struct Collector {
    pub(crate) url: String,
    pub(crate) requests: Requests,
}

pub struct Metric {
    pub unit: String,
    /// `counter`, `level`, `gauge` or `histogram`.
    pub kind: &'static str,
    /// The attributes and the value of each. That of a histogram is how much it has measured.
    pub series: BTreeSet<String>,
}

impl Collector {
    pub async fn start() -> Self {
        let requests = Requests::default();
        let router = Router::new()
            .route(
                "/v1/{kind}",
                post(
                    async |State(requests): State<Requests>,
                           Path(kind): Path<String>,
                           headers: HeaderMap,
                           body: Bytes| {
                        requests.lock().unwrap().push((kind, headers, body));
                    },
                ),
            )
            .with_state(Arc::clone(&requests));
        Self {
            url: serve(router).await,
            requests,
        }
    }

    /// Exports to this collector, with the header `x-token: collector-token`.
    pub fn telemetry(&self, app: &App) -> Telemetry {
        telemetry_to(app, &self.url)
    }

    pub fn telemetry_without_traces(&self, app: &App) -> Telemetry {
        let exporters = Exporters {
            traces: None,
            ..exporters_to(app, &self.url, &config_with_token())
        };
        Telemetry::new(app, exporters)
    }

    pub fn telemetry_without_metrics(&self, app: &App) -> Telemetry {
        let exporters = Exporters {
            metrics: None,
            ..exporters_to(app, &self.url, &config_with_token())
        };
        Telemetry::new(app, exporters)
    }

    /// Checks that traces, metrics and logs arrived in the name of `app`, with the token only in
    /// the headers and with none of the words in `private`.
    #[track_caller]
    pub fn assert_nothing_private(&self, app: &App, private: &[&str]) {
        let requests = self.requests.lock().unwrap();
        let kinds: BTreeSet<_> = requests.iter().map(|(kind, ..)| kind.as_str()).collect();
        assert_eq!(kinds, BTreeSet::from(["logs", "metrics", "traces"]));
        for (kind, headers, body) in &*requests {
            assert_eq!(headers["x-token"], "collector-token");
            let body = String::from_utf8_lossy(body);
            for word in ["service.name", app.name, app.crate_name, app.version] {
                assert!(body.contains(word), "{kind} without {word}");
            }
            for word in private.iter().chain(&["collector-token"]) {
                assert!(!body.contains(word), "{kind} contains {word}");
            }
        }
    }

    pub(crate) fn exported<T: Message + Default>(&self, kind: &str) -> Vec<T> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|(path, ..)| path == kind)
            .map(|(_, _, body)| T::decode(body.clone()).unwrap())
            .collect()
    }

    /// By name.
    pub fn spans(&self) -> BTreeMap<String, Vec<Span>> {
        let mut spans = BTreeMap::<_, Vec<_>>::new();
        let exported = self
            .exported::<ExportTraceServiceRequest>("traces")
            .into_iter()
            .flat_map(|request| request.resource_spans)
            .flat_map(|resource| resource.scope_spans)
            .flat_map(|scope| scope.spans);
        for span in exported {
            spans.entry(span.name.clone()).or_default().push(span);
        }
        spans
    }

    /// The IDs of the spans to which the messages belong.
    pub fn logs(&self) -> BTreeMap<String, Vec<u8>> {
        self.exported::<ExportLogsServiceRequest>("logs")
            .into_iter()
            .flat_map(|request| request.resource_logs)
            .flat_map(|resource| resource.scope_logs)
            .flat_map(|scope| scope.log_records)
            .map(|record| (text(record.body.unwrap().value), record.span_id))
            .collect()
    }

    /// The metrics of the last export, by name.
    pub fn metrics(&self) -> BTreeMap<String, Metric> {
        let exports = self.exported::<ExportMetricsServiceRequest>("metrics");
        let last = exports.into_iter().next_back().unwrap();
        last.resource_metrics
            .into_iter()
            .flat_map(|resource| resource.scope_metrics)
            .flat_map(|scope| scope.metrics)
            .map(|metric| {
                let (kind, series) = match metric.data.unwrap() {
                    Data::Gauge(gauge) => ("gauge", numbers(gauge.data_points)),
                    Data::Sum(sum) if sum.is_monotonic => ("counter", numbers(sum.data_points)),
                    Data::Sum(sum) => ("level", numbers(sum.data_points)),
                    Data::Histogram(histogram) => {
                        let points = histogram.data_points.into_iter();
                        let series = points.map(|p| series(p.attributes, p.count));
                        ("histogram", series.collect())
                    }
                    other => panic!("{} is {other:?}", metric.name),
                };
                let unit = metric.unit;
                (metric.name, Metric { unit, kind, series })
            })
            .collect()
    }
}

fn numbers(points: Vec<NumberDataPoint>) -> BTreeSet<String> {
    let points = points.into_iter().map(|point| match point.value.unwrap() {
        number_data_point::Value::AsInt(value) => series(point.attributes, value),
        number_data_point::Value::AsDouble(value) => series(point.attributes, value),
    });
    points.collect()
}

fn series(attributes: Vec<KeyValue>, value: impl ToString) -> String {
    let mut parts: Vec<_> = attributes
        .into_iter()
        .map(|attribute| {
            let value = text(attribute.value.unwrap().value);
            format!("{}={value}", attribute.key)
        })
        .collect();
    parts.sort();
    parts.push(value.to_string());
    parts.join(" ")
}

pub(crate) fn text(value: Option<Value>) -> String {
    match value {
        Some(Value::StringValue(text)) => text,
        Some(Value::IntValue(number)) => number.to_string(),
        other => panic!("unexpected value {other:?}"),
    }
}
