//! The way of one upload through the router, a check and the webhook, with a local collector.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, post},
};
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{KeyValue, any_value::Value},
    metrics::v1::metric::Data,
    trace::v1::Span,
};
use prost::Message;
use serde_json::{Value as Json, json};
use tokio::{net::TcpListener, time::timeout};
use tower::ServiceExt;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use super::{
    Telemetry, Work,
    export::{Connection, Exporters},
};
use crate::{
    api::{self, ApiConfig},
    checks,
    config::{BucketConfig, Provider, Secret, TelemetryConfig, WebhookConfig},
    storage::{Bucket, Buckets},
    store::testing::TestDatabase,
    testing::{api_key, bucket_config, lease_keeper, upload_settings},
    webhooks,
    worker::Shutdown,
};

const PATIENCE: Duration = Duration::from_secs(10);
const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
const CALLER_SPAN_ID: &str = "b7ad6b7169203331";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

#[tokio::test]
async fn continues_the_trace_of_the_caller() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    let _guard = tracing_subscriber::registry()
        .with(telemetry.log_layer())
        .set_default();
    let upload = Journey::of_one_upload(telemetry.clone()).await;
    telemetry.shutdown().await;

    let spans = collector.spans();
    let create = &spans["POST /v1/uploads"][0];
    assert_eq!(hex::encode(&create.trace_id), TRACE_ID);
    assert_eq!(hex::encode(&create.parent_span_id), CALLER_SPAN_ID);
    assert_eq!(upload.stored_traceparent, traceparent_of(create));
    let work = || spans["check"].iter().chain(&spans["delivery"]);
    for span in work() {
        assert_eq!(hex::encode(&span.trace_id), TRACE_ID);
        assert_eq!(span.parent_span_id, create.span_id);
    }
    let deliveries: BTreeSet<_> = spans["delivery"].iter().map(traceparent_of).collect();
    assert_eq!(deliveries, upload.webhook_traceparents);
    assert_eq!(deliveries.len(), 2);
    let names: Vec<_> = spans.keys().map(String::as_str).collect();
    let expected = [
        "POST /v1/uploads",
        "POST /v1/uploads/{id}/check",
        "check",
        "delivery",
    ];
    assert_eq!(names, expected);

    let logs = collector.logs();
    let (_, check_log) = logs
        .iter()
        .find(|(message, _)| message == "checked")
        .unwrap();
    assert!(spans["check"].iter().any(|span| span.span_id == *check_log));
}

#[tokio::test]
async fn passes_the_trace_of_the_caller_on_when_telemetry_is_off() {
    let upload = Journey::of_one_upload(Telemetry::default()).await;
    assert_eq!(upload.stored_traceparent, caller());
    assert_eq!(upload.webhook_traceparents, BTreeSet::from([caller()]));
}

#[tokio::test]
async fn passes_the_trace_of_the_caller_on_when_traces_are_not_exported() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::new(Exporters {
        traces: None,
        ..exporters_to(&collector.url)
    });
    let upload = Journey::of_one_upload(telemetry.clone()).await;
    telemetry.shutdown().await;
    assert_eq!(upload.stored_traceparent, caller());
    assert_eq!(upload.webhook_traceparents, BTreeSet::from([caller()]));
    assert_eq!(collector.metrics().len(), 3);
}

#[tokio::test]
async fn exports_few_metrics_with_few_attributes() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    Journey::of_one_upload(telemetry.clone()).await;
    let job = Work::Job {
        kind: "thumbnail".to_owned(),
    };
    for work in [Work::Check, job] {
        let failure = async { Err("failed") };
        telemetry.clone().record_work(work, None, failure).await;
    }
    telemetry.shutdown().await;

    let expected = [
        (
            "http.server.request.duration",
            vec![
                "http.request.method=POST http.response.status_code=201 http.route=/v1/uploads \
                 url.scheme=http",
                "http.request.method=POST http.response.status_code=202 \
                 http.route=/v1/uploads/{id}/check url.scheme=http",
            ],
        ),
        (
            "sous_files.check.duration",
            vec!["outcome=completed", "outcome=failed"],
        ),
        (
            "sous_files.delivery.try.duration",
            vec!["outcome=delivered"],
        ),
        (
            "sous_files.job.duration",
            vec!["kind=thumbnail outcome=failed"],
        ),
    ];
    let metrics = collector.metrics();
    let metrics: Vec<_> = metrics
        .iter()
        .map(|(name, series)| (name.as_str(), series.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(metrics, expected);
}

#[tokio::test]
async fn exports_nothing_private() {
    let collector = Collector::start().await;
    let telemetry = collector.telemetry();
    // Lets everything through that libraries log, at every level.
    let _guard = tracing_subscriber::registry()
        .with(telemetry.log_layer())
        .set_default();
    let upload = Journey::of_one_upload(telemetry.clone()).await;
    telemetry.shutdown().await;

    let requests = collector.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (path, headers, body) in &*requests {
        assert_eq!(headers["x-token"], "collector-token");
        assert!(contains(body, "service.name"), "{path}");
        assert!(contains(body, "sous-files"), "{path}");
        let signature = upload.url.split_once("X-Amz-Signature=").unwrap().1;
        for private in [
            signature,
            "X-Amz-",
            "collector-token",
            "web-secret",
            "private-key",
            "private-owner",
            "private-metadata",
            "whsec",
            "v1,",
            "/hooks",
            // The exporter uses it too.
            "hyper",
        ] {
            assert!(!contains(body, private), "{path} contains {private}");
        }
    }
}

#[tokio::test]
async fn stops_in_time_without_a_working_collector() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = format!("http://{}", silent.local_addr().unwrap());
    let stop = async |url: &str| {
        let telemetry = Telemetry::new(exporters_to(url));
        let work = async { Ok("completed") };
        telemetry.clone().record_work(Work::Check, None, work).await;
        let started_at = Instant::now();
        telemetry.shutdown().await;
        started_at.elapsed()
    };
    let (refused, unanswered) = tokio::join!(stop("http://127.0.0.1:1"), stop(&silent_url));
    assert!(refused < Duration::from_secs(4), "{refused:?}");
    assert!(unanswered < Duration::from_secs(7), "{unanswered:?}");
}

fn caller() -> String {
    format!("00-{TRACE_ID}-{CALLER_SPAN_ID}-01")
}

fn traceparent_of(span: &Span) -> String {
    let (trace_id, span_id) = (hex::encode(&span.trace_id), hex::encode(&span.span_id));
    format!("00-{trace_id}-{span_id}-01")
}

fn contains(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

fn exporters_to(url: &str) -> Exporters {
    let connection = Connection::new(&TelemetryConfig {
        headers: vec![("x-token".to_owned(), Secret::new("collector-token"))],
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

impl Collector {
    async fn start() -> Self {
        let requests = Requests::default();
        let router = Router::new()
            .route(
                "/v1/{signal}",
                post(
                    async |State(requests): State<Requests>,
                           Path(signal): Path<String>,
                           headers: HeaderMap,
                           body: Bytes| {
                        requests.lock().unwrap().push((signal, headers, body));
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

    fn exported<T: Message + Default>(&self, signal: &str) -> Vec<T> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|(path, ..)| path == signal)
            .map(|(_, _, body)| T::decode(body.clone()).unwrap())
            .collect()
    }

    /// By name.
    fn spans(&self) -> BTreeMap<String, Vec<Span>> {
        let mut spans = BTreeMap::<_, Vec<_>>::new();
        for request in self.exported::<ExportTraceServiceRequest>("traces") {
            let scopes = request
                .resource_spans
                .into_iter()
                .flat_map(|r| r.scope_spans);
            for span in scopes.flat_map(|scope| scope.spans) {
                spans.entry(span.name.clone()).or_default().push(span);
            }
        }
        spans
    }

    /// Messages with the ID of the span they belong to.
    fn logs(&self) -> Vec<(String, Vec<u8>)> {
        self.exported::<ExportLogsServiceRequest>("logs")
            .into_iter()
            .flat_map(|request| request.resource_logs)
            .flat_map(|resource| resource.scope_logs)
            .flat_map(|scope| scope.log_records)
            .map(|record| (text(record.body.unwrap().value), record.span_id))
            .collect()
    }

    /// The attributes of every series by the name of its metric.
    fn metrics(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut metrics = BTreeMap::<_, BTreeSet<_>>::new();
        for request in self.exported::<ExportMetricsServiceRequest>("metrics") {
            let scopes = request
                .resource_metrics
                .into_iter()
                .flat_map(|r| r.scope_metrics);
            for metric in scopes.flat_map(|scope| scope.metrics) {
                let Some(Data::Histogram(histogram)) = metric.data else {
                    panic!("{} is not a histogram", metric.name);
                };
                let series = histogram
                    .data_points
                    .into_iter()
                    .map(|p| labels(p.attributes));
                metrics.entry(metric.name).or_default().extend(series);
            }
        }
        metrics
    }
}

fn labels(attributes: Vec<KeyValue>) -> String {
    let mut labels: Vec<_> = attributes
        .into_iter()
        .map(|attribute| {
            let value = text(attribute.value.unwrap().value);
            format!("{}={value}", attribute.key)
        })
        .collect();
    labels.sort();
    labels.join(" ")
}

fn text(value: Option<Value>) -> String {
    match value {
        Some(Value::StringValue(text)) => text,
        Some(Value::IntValue(number)) => number.to_string(),
        other => panic!("unexpected value {other:?}"),
    }
}

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

/// The bucket and the webhook endpoint of a [`Journey`].
#[derive(Clone, Default)]
struct Outside {
    has_file: Arc<AtomicBool>,
    webhooks: Arc<Mutex<Vec<HeaderMap>>>,
}

impl Outside {
    async fn start(&self) -> String {
        let router = Router::new()
            .route("/hooks", post(Self::receive))
            .route("/bucket/{key}", any(Self::file))
            .with_state(self.clone());
        serve(router).await
    }

    async fn receive(State(outside): State<Self>, headers: HeaderMap) {
        outside.webhooks.lock().unwrap().push(headers);
    }

    async fn file(State(outside): State<Self>) -> Response {
        if outside.has_file.load(Ordering::Relaxed) {
            ([("content-type", "image/png"), ("etag", "\"1\"")], PNG).into_response()
        } else {
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

struct Journey {
    url: String,
    stored_traceparent: String,
    webhook_traceparents: BTreeSet<String>,
}

impl Journey {
    /// Creates an upload, stores its file, and waits until both events are delivered.
    async fn of_one_upload(telemetry: Telemetry) -> Self {
        let outside = Outside::default();
        let outside_url = outside.start().await;
        let database = TestDatabase::new();
        let store = database.open().await;
        let http = reqwest::Client::new();
        let bucket = Arc::new(Bucket::new(
            BucketConfig {
                name: "bucket".to_owned(),
                ..bucket_config(Provider::Seaweedfs, &outside_url)
            },
            http.clone(),
        ));
        let buckets = Arc::new(Buckets::from([("photos".to_owned(), bucket)]));
        let api = ApiConfig {
            api_keys: vec![api_key("web")],
            uploads: upload_settings(),
            recipes: Arc::default(),
            max_concurrent_requests: 10,
            client: http.clone(),
            telemetry: telemetry.clone(),
        };
        let router = api::router(store.clone(), Arc::clone(&buckets), api);

        let health = Request::get("/health/live").body(Body::empty()).unwrap();
        assert_eq!(call(&router, health).await.0, StatusCode::OK);
        let (status, created) = call(&router, create_request()).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().unwrap();
        outside.has_file.store(true, Ordering::Relaxed);
        let check = Request::post(format!("/v1/uploads/{id}/check"))
            .header("authorization", "Bearer web-secret")
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(&router, check).await.0, StatusCode::ACCEPTED);

        let shutdown = Shutdown::default();
        let keeper = lease_keeper(&store, &shutdown);
        let webhook = WebhookConfig {
            url: format!("{outside_url}/hooks").parse().unwrap(),
            keys: vec![vec![1; 32]],
            max_concurrent_deliveries: 1,
        };
        let checks = checks::run(
            keeper.clone(),
            buckets,
            Arc::default(),
            upload_settings(),
            telemetry.clone(),
            shutdown.clone(),
        );
        let deliveries = webhooks::run(keeper, webhook, http, telemetry, shutdown.clone());
        let stop = async {
            while outside.webhooks.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            shutdown.stop.cancel();
        };
        let work = async { tokio::join!(checks, deliveries, stop) };
        timeout(PATIENCE, work).await.expect("both events arrive");

        let upload = store.upload("web", id).await.unwrap().unwrap().upload;
        let webhooks = outside.webhooks.lock().unwrap();
        Self {
            url: created["request"]["url"].as_str().unwrap().to_owned(),
            stored_traceparent: upload.traceparent.unwrap(),
            webhook_traceparents: webhooks
                .iter()
                .map(|headers| headers["traceparent"].to_str().unwrap().to_owned())
                .collect(),
        }
    }
}

async fn call(router: &Router, request: Request<Body>) -> (StatusCode, Json) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

fn create_request() -> Request<Body> {
    let body = json!({
        "bucket": "photos",
        "key": "private-key",
        "content_type": "image/png",
        "size": PNG.len(),
        "owner": "private-owner",
        "metadata": { "note": "private-metadata" },
    });
    Request::post("/v1/uploads")
        .header("authorization", "Bearer web-secret")
        .header("content-type", "application/json")
        .header("idempotency-key", "request-1")
        .header("traceparent", caller())
        .body(body.to_string().into())
        .unwrap()
}
