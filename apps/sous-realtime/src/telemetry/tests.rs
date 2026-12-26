//! What reaches a local collector. These tests have a runtime with a single thread, as the server.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    routing::post,
};
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use jiff::Timestamp;
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{KeyValue, any_value::Value},
    metrics::v1::{NumberDataPoint, metric::Data, number_data_point},
    trace::v1::{Span, span::SpanKind, status::StatusCode as SpanStatus},
};
use prost::Message;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::layer::SubscriberExt;

use super::{
    Telemetry, current_traceparent,
    export::{Connection, Exporters},
    testing::{collect_logs, serve, url_of},
};
use crate::{
    api::Api,
    codes::{ClientError, Disconnect},
    config::{self, RedisSettings, TelemetryConfig, WebhookSettings},
    node::{Event, Inbox, Node, PublishOptions, Subject, testing},
    outgoing,
    webhooks::Webhooks,
};

const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
const CALLER_SPAN_ID: &str = "b7ad6b7169203331";
const API_KEY: &str = "private-key";
const PUBLICATION: &str = r#"{"channel":"private-channel","data":"private-data"}"#;

#[tokio::test]
async fn records_requests_and_backend_calls_as_spans() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    let _logs = collect_logs(tracing_subscriber::registry().with(telemetry.log_layer()));
    let server = Server::new(&telemetry);
    assert_eq!(server.call(publication()).await, StatusCode::OK);
    assert_eq!(server.call(probe("live")).await, StatusCode::OK);
    let answered = telemetry.record_backend_call("connect", async {
        info!("the backend was asked");
        Ok::<_, ()>(outgoing::json_headers())
    });
    let sent_headers = answered.await.unwrap();
    let failed = telemetry.record_backend_call("rpc", async { Err::<(), _>(()) });
    assert!(failed.await.is_err());
    telemetry.shutdown().await;

    let spans = collector.spans();
    let names: Vec<_> = spans.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["POST /api/publish", "backend connect", "backend rpc"]
    );
    let request = &spans["POST /api/publish"];
    assert_eq!(request.kind(), SpanKind::Server);
    assert_eq!(hex::encode(&request.trace_id), TRACE_ID);
    assert_eq!(hex::encode(&request.parent_span_id), CALLER_SPAN_ID);
    let call = &spans["backend connect"];
    assert_eq!(call.kind(), SpanKind::Client);
    let (trace_id, span_id) = (hex::encode(&call.trace_id), hex::encode(&call.span_id));
    let traceparent = format!("00-{trace_id}-{span_id}-01");
    assert_eq!(sent_headers["traceparent"], traceparent);
    assert_ne!(trace_id, TRACE_ID);

    let has_failed = |name: &str| {
        let status = spans[name].status.as_ref();
        status.is_some_and(|status| status.code() == SpanStatus::Error)
    };
    assert!(has_failed("backend rpc"));
    assert!(!has_failed("backend connect") && !has_failed("POST /api/publish"));

    let logs = collector.logs();
    assert_eq!(logs["the backend was asked"], call.span_id);
}

#[tokio::test]
async fn exports_the_numbers_of_all_shards_with_few_attributes() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    let server = Server::new(&telemetry);
    let node = &server.node;
    telemetry.observe(node);
    // Only the last values are exported, so what happens after `observe` must be in them.
    for _ in 0..3 {
        node.place(0);
    }
    node.remove_connection(0);
    for (stats, factor) in node.stats().zip([1, 10]) {
        stats.subscriptions.add(2 * factor as u32);
        stats.received_messages.add(3 * factor);
        stats.received_bytes.add(4 * factor);
        stats.sent_messages.add(5 * factor);
        stats.sent_bytes.add(6 * factor);
        stats.recovered.add(7 * factor);
        stats.not_recovered.add(8 * factor);
        stats.commands.add("subscribe");
        stats.errors.add(ClientError::PERMISSION_DENIED.code);
        stats.disconnects.add(Disconnect::SLOW.code);
    }
    let first = node.stats().next().unwrap();
    first.commands.add("publish");
    // The backend can choose any code.
    for code in 1000..1100_u16 {
        first.errors.add(u32::from(code) + 1_000_000);
        first.disconnects.add(code + 3000);
    }
    node.join("a", 0);
    node.join("b", 1);
    let large = testing::message(vec![b'1'; 5 * 1024 * 1024]);
    let namespace = node.namespace("a").unwrap();
    let result = node.publish("a", namespace, large, PublishOptions::default());
    result.await.unwrap();
    assert!(node.is_congested());
    let waiting = node.waiting_bytes();
    assert!(waiting > 5 * 1024 * 1024);
    telemetry.shutdown().await;

    let waiting = waiting.to_string();
    let expected = [
        (
            "sous_realtime.channel.count",
            "{channel}",
            "level",
            vec!["2"],
        ),
        (
            "sous_realtime.client.io",
            "By",
            "counter",
            vec![
                "network.io.direction=receive 44",
                "network.io.direction=transmit 66",
            ],
        ),
        (
            "sous_realtime.client.messages",
            "{message}",
            "counter",
            vec![
                "network.io.direction=receive 33",
                "network.io.direction=transmit 55",
            ],
        ),
        (
            "sous_realtime.command.errors",
            "{error}",
            "counter",
            vec!["code=103 2", "code=other 100"],
        ),
        (
            "sous_realtime.commands",
            "{command}",
            "counter",
            vec!["method=publish 1", "method=subscribe 2"],
        ),
        (
            "sous_realtime.connection.count",
            "{connection}",
            "level",
            vec!["2"],
        ),
        (
            "sous_realtime.disconnects",
            "{disconnect}",
            "counter",
            vec!["code=3008 2", "code=other 100"],
        ),
        ("sous_realtime.node.congested", "1", "gauge", vec!["1"]),
        (
            "sous_realtime.recoveries",
            "{recovery}",
            "counter",
            vec!["outcome=not_recovered 88", "outcome=recovered 77"],
        ),
        (
            "sous_realtime.shard.queue.size",
            "By",
            "level",
            vec![waiting.as_str()],
        ),
        (
            "sous_realtime.subscription.count",
            "{subscription}",
            "level",
            vec!["22"],
        ),
        ("sous_realtime.user.count", "{user}", "level", vec!["0"]),
    ];
    let metrics = collector.metrics();
    let metrics: Vec<_> = metrics
        .iter()
        .map(|(name, metric)| {
            let series = metric.series.iter().map(String::as_str).collect();
            (name.as_str(), metric.unit.as_str(), metric.kind, series)
        })
        .collect();
    assert_eq!(metrics, expected);
}

#[tokio::test]
async fn measures_redis_and_the_backend() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    let nobody = "127.0.0.1:1";
    let settings = WebhookSettings {
        url: format!("http://{nobody}/private").parse().unwrap(),
        keys: vec![vec![1; 32]],
    };
    let webhooks = Webhooks::new(settings, telemetry.clone()).unwrap();
    let redis = RedisSettings {
        client: redis::Client::open(format!("redis://{nobody}")).unwrap(),
        prefix: "private".to_owned(),
    };
    let (node, _inboxes) = testing::node_with(redis, webhooks);
    telemetry.observe(&node);
    let event = |channel: &str| Event {
        subject: Subject::Channel(channel.into()),
        is_there: true,
        timestamp: Timestamp::now(),
        last_active: None,
    };
    let webhooks = node.webhooks.as_ref().unwrap();
    webhooks.send(&[event("a"), event("b")]).await.unwrap_err();
    for _ in 0..2 {
        let call = telemetry.record_backend_call("connect", async { Ok::<_, ()>(()) });
        call.await.unwrap();
    }
    telemetry.shutdown().await;

    let metrics = collector.metrics();
    for (name, unit, kind, series) in [
        (
            "sous_realtime.backend.duration",
            "s",
            "histogram",
            &[
                "method=connect outcome=answered 2",
                "method=webhook outcome=failed 1",
            ][..],
        ),
        (
            "sous_realtime.webhook.events",
            "{event}",
            "counter",
            &["outcome=delivered 0", "outcome=failed 2"],
        ),
        (
            "sous_realtime.redis.interruptions",
            "{interruption}",
            "counter",
            &["0"],
        ),
        ("sous_realtime.redis.up", "1", "gauge", &["0"]),
    ] {
        let metric = &metrics[name];
        assert_eq!((metric.unit.as_str(), metric.kind), (unit, kind), "{name}");
        assert!(metric.series.iter().eq(series), "{:?}", metric.series);
    }
}

#[tokio::test]
async fn measures_requests_by_method_and_status() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    let server = Server::new(&telemetry);
    let request = |method: &str, path: &str, body: &str| {
        let request = Request::builder().method(method).uri(path);
        let request = request.header("x-api-key", API_KEY);
        request.body(Body::from(body.to_owned())).unwrap()
    };
    let without_key = Request::post("/api/publish").body(Body::empty()).unwrap();
    for (request, status) in [
        (publication(), 200),
        (publication(), 200),
        (request("POST", "/api/publish?private-query", "{"), 400),
        (without_key, 401),
        (request("GET", "/api/publish", ""), 405),
        (request("PRIVATE", "/api/publish", ""), 405),
        (request("POST", "/api/private-path", ""), 404),
        (probe("ready"), 200),
    ] {
        assert_eq!(server.call(request).await, status);
    }
    telemetry.shutdown().await;

    let metrics = collector.metrics();
    let metric = &metrics["http.server.request.duration"];
    assert_eq!((metric.unit.as_str(), metric.kind), ("s", "histogram"));
    let expected = [
        ("GET", 405, 1),
        ("POST", 200, 2),
        ("POST", 400, 1),
        ("POST", 401, 1),
        ("_OTHER", 405, 1),
    ]
    .map(|(method, status, count)| {
        format!(
            "http.request.method={method} http.response.status_code={status} \
             http.route=/api/publish url.scheme=http {count}"
        )
    });
    assert_eq!(metric.series, BTreeSet::from(expected));
}

#[tokio::test]
async fn exports_nothing_private() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    let _logs = collect_logs(tracing_subscriber::registry().with(telemetry.log_layer()));
    let server = Server::new(&telemetry);
    telemetry.observe(&server.node);
    server.node.join("private-channel", 0);
    assert_eq!(server.call(publication()).await, StatusCode::OK);
    info!("published");
    info!(target: "library", "private message");
    telemetry.shutdown().await;

    let requests = collector.requests.lock().unwrap();
    let kinds: BTreeSet<_> = requests.iter().map(|(kind, ..)| kind.as_str()).collect();
    assert_eq!(kinds, BTreeSet::from(["logs", "metrics", "traces"]));
    for (kind, headers, body) in &*requests {
        assert_eq!(headers["x-token"], "collector-token");
        let body = String::from_utf8_lossy(body);
        assert!(body.contains("service.name"), "{kind}");
        assert!(body.contains("sous-realtime"), "{kind}");
        for private in ["private", "collector-token"] {
            assert!(!body.contains(private), "{kind} contains {private}");
        }
    }
}

#[tokio::test]
async fn does_nothing_when_it_is_off() {
    let telemetry = Telemetry::default();
    let server = Server::new(&telemetry);
    telemetry.observe(&server.node);
    assert_eq!(Arc::strong_count(&server.node), server.owners);
    assert_eq!(server.call(publication()).await, StatusCode::OK);
    let call = telemetry.record_backend_call("connect", async { Ok::<_, ()>(1) });
    assert_eq!(call.await, Ok(1));
    assert_eq!(current_traceparent(), None);
    assert!(
        telemetry
            .log_layer::<tracing_subscriber::Registry>()
            .is_none()
    );
    telemetry.shutdown().await;
}

#[tokio::test]
async fn stops_in_time_without_a_working_collector() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = url_of(&silent);
    let stop = async |url: &str| {
        let telemetry = Telemetry::new(exporters_to(url));
        let server = Server::new(&telemetry);
        telemetry.observe(&server.node);
        assert_eq!(server.call(publication()).await, StatusCode::OK);
        let started_at = Instant::now();
        telemetry.shutdown().await;
        started_at.elapsed()
    };
    let (refused, unanswered) = tokio::join!(stop("http://127.0.0.1:1"), stop(&silent_url));
    assert!(refused < Duration::from_secs(4), "{refused:?}");
    assert!(unanswered < Duration::from_secs(7), "{unanswered:?}");
}

/// The server API of a node without clients.
struct Server {
    node: Arc<Node>,
    /// Those who share the node.
    owners: usize,
    api: Api,
    /// Messages for a shard are only kept as long as its inbox.
    _inboxes: Vec<Inbox>,
}

impl Server {
    fn new(telemetry: &Telemetry) -> Self {
        let (node, inboxes) = testing::node("[default]", 2);
        let hash = hex::encode(Sha256::digest(API_KEY));
        let keys = format!("[web]\nsecret_sha256 = '{hash}'");
        let keys = config::api_keys(&keys, &node.config.namespaces).unwrap();
        let api = Api::new(Arc::clone(&node), keys, telemetry);
        Self {
            owners: Arc::strong_count(&node),
            node,
            api,
            _inboxes: inboxes,
        }
    }

    async fn call(&self, mut request: Request<Body>) -> StatusCode {
        self.api.authorize(&mut request);
        let router = TowerToHyperService::new(self.api.router.clone());
        router.call(request).await.unwrap().status()
    }
}

fn publication() -> Request<Body> {
    Request::post("/api/publish")
        .header("x-api-key", API_KEY)
        .header("traceparent", format!("00-{TRACE_ID}-{CALLER_SPAN_ID}-01"))
        .body(PUBLICATION.into())
        .unwrap()
}

fn probe(name: &str) -> Request<Body> {
    let request = Request::get(format!("/health/{name}"));
    request.body(Body::empty()).unwrap()
}

fn exporters_to(url: &str) -> Exporters {
    let connection = Connection::new(&TelemetryConfig {
        headers: vec![("x-token".to_owned(), "collector-token".to_owned())],
    })
    .unwrap();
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

type Requests = Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>;

struct Collector {
    url: String,
    requests: Requests,
}

struct Metric {
    unit: String,
    kind: &'static str,
    /// The attributes and the value of each.
    series: BTreeSet<String>,
}

impl Collector {
    async fn start() -> Self {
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

    fn telemetry(&self) -> Telemetry {
        Telemetry::new(exporters_to(&self.url))
    }

    fn exported<T: Message + Default>(&self, kind: &str) -> Vec<T> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|(path, ..)| path == kind)
            .map(|(_, _, body)| T::decode(body.clone()).unwrap())
            .collect()
    }

    /// By name.
    fn spans(&self) -> BTreeMap<String, Span> {
        self.exported::<ExportTraceServiceRequest>("traces")
            .into_iter()
            .flat_map(|request| request.resource_spans)
            .flat_map(|resource| resource.scope_spans)
            .flat_map(|scope| scope.spans)
            .map(|span| (span.name.clone(), span))
            .collect()
    }

    /// The IDs of the spans to which the messages belong.
    fn logs(&self) -> BTreeMap<String, Vec<u8>> {
        self.exported::<ExportLogsServiceRequest>("logs")
            .into_iter()
            .flat_map(|request| request.resource_logs)
            .flat_map(|resource| resource.scope_logs)
            .flat_map(|scope| scope.log_records)
            .map(|record| (text(record.body.unwrap().value), record.span_id))
            .collect()
    }

    /// The metrics of the last export, by name.
    fn metrics(&self) -> BTreeMap<String, Metric> {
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
    let points = points.into_iter().map(|point| {
        let Some(number_data_point::Value::AsInt(value)) = point.value else {
            panic!("not a whole number: {point:?}");
        };
        series(point.attributes, value)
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

fn text(value: Option<Value>) -> String {
    match value {
        Some(Value::StringValue(text)) => text,
        Some(Value::IntValue(number)) => number.to_string(),
        other => panic!("unexpected value {other:?}"),
    }
}
