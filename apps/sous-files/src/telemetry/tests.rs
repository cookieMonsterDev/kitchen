//! The way of one upload through the router, a check and the webhook, with a local collector.

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, post},
};
use kitchen_telemetry::testing::{Collector, export_logs, traceparent_of};
use kitchen_webhooks::SigningKeys;
use serde_json::{Value as Json, json};
use tokio::time::timeout;
use tower::ServiceExt;

use super::{APP, Telemetry, Work};
use crate::{
    api::{self, ApiConfig},
    checks,
    config::{BucketConfig, Provider, WebhookConfig},
    model::DeliveryScope,
    storage::{Bucket, Buckets},
    store::testing::TestDatabase,
    testing::{api_key, bucket_config, lease_keeper, serve, upload_settings},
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
    let telemetry = Telemetry::new(collector.telemetry(&APP));
    let _logs = export_logs(&telemetry.shared);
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
        "POST /v1/uploads/{id}/download",
        "check",
        "delivery",
    ];
    assert_eq!(names, expected);

    let check_log = &collector.logs()["checked"];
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
    let telemetry = Telemetry::new(collector.telemetry_without_traces(&APP));
    let upload = Journey::of_one_upload(telemetry.clone()).await;
    telemetry.shutdown().await;
    assert_eq!(upload.stored_traceparent, caller());
    assert_eq!(upload.webhook_traceparents, BTreeSet::from([caller()]));
    assert_eq!(collector.metrics().len(), 3);
}

#[tokio::test]
async fn exports_few_metrics_with_few_attributes() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::new(collector.telemetry(&APP));
    Journey::of_one_upload(telemetry.clone()).await;
    let job = Work::Job {
        kind: "thumbnail".to_owned(),
    };
    for work in [Work::Check, Work::Deletion, job] {
        let failure = async { Err("failed") };
        telemetry.clone().record_work(work, None, failure).await;
    }
    telemetry.shutdown().await;

    let expected = [
        (
            "http.server.request.duration",
            vec![
                "http.request.method=POST http.response.status_code=200 \
                 http.route=/v1/uploads/{id}/download url.scheme=http 1",
                "http.request.method=POST http.response.status_code=201 http.route=/v1/uploads \
                 url.scheme=http 1",
                "http.request.method=POST http.response.status_code=202 \
                 http.route=/v1/uploads/{id}/check url.scheme=http 1",
            ],
        ),
        (
            "sous_files.check.duration",
            vec!["outcome=completed 1", "outcome=failed 1"],
        ),
        ("sous_files.deletion.duration", vec!["outcome=failed 1"]),
        (
            "sous_files.delivery.try.duration",
            vec!["outcome=delivered 2"],
        ),
        (
            "sous_files.job.duration",
            vec!["kind=thumbnail outcome=failed 1"],
        ),
    ];
    let metrics = collector.metrics();
    let metrics: Vec<_> = metrics
        .iter()
        .map(|(name, metric)| {
            assert_eq!((&*metric.unit, metric.kind), ("s", "histogram"), "{name}");
            let series = metric.series.iter().map(String::as_str).collect();
            (name.as_str(), series)
        })
        .collect();
    assert_eq!(metrics, expected);
}

#[tokio::test]
async fn exports_nothing_private() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::new(collector.telemetry(&APP));
    let _logs = export_logs(&telemetry.shared);
    let upload = Journey::of_one_upload(telemetry.clone()).await;
    telemetry.shutdown().await;

    let signature = upload.url.split_once("X-Amz-Signature=").unwrap().1;
    let private = [
        signature,
        "X-Amz-",
        "web-secret",
        "private-key",
        "private-owner",
        "private-metadata",
        "private-filename",
        "whsec",
        "v1,",
        "/hooks",
        // The exporter uses it too.
        "hyper",
    ];
    collector.assert_nothing_private(&APP, &private);
}

fn caller() -> String {
    format!("00-{TRACE_ID}-{CALLER_SPAN_ID}-01")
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
    /// Creates an upload, stores its file, waits until both events are delivered, and asks for a
    /// download URL.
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
            lease_duration: crate::testing::LEASE,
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
            name: None,
            scope: DeliveryScope::All,
            url: format!("{outside_url}/hooks").parse().unwrap(),
            keys: SigningKeys::parse("whsec_AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=").unwrap(),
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
        let deliveries = webhooks::run(keeper, vec![webhook], http, telemetry, shutdown.clone());
        let stop = async {
            while outside.webhooks.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            shutdown.stop.cancel();
        };
        let work = async { tokio::join!(checks, deliveries, stop) };
        timeout(PATIENCE, work).await.expect("both events arrive");

        let download = Request::post(format!("/v1/uploads/{id}/download"))
            .header("authorization", "Bearer web-secret")
            .header("content-type", "application/json")
            .body(r#"{"filename":"private-filename"}"#.into())
            .unwrap();
        let (status, download) = call(&router, download).await;
        assert_eq!(status, StatusCode::OK, "{download}");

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
