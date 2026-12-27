//! Exporting to services such as Sentry, which take only some kinds of telemetry, below a path
//! of their own.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Uri},
};

use crate::support::{
    COMPLETION_EVENTS, Database, SEAWEEDFS, ServerConfig, WebhookReceiver, eventually, serve,
    upload_request,
};

const FILE: &[u8] = b"hello";

/// The paths and tokens of all requests.
type Requests = Arc<Mutex<BTreeSet<(String, String)>>>;

async fn record(State(requests): State<Requests>, uri: Uri, headers: HeaderMap) {
    let token = headers["x-sentry-auth"].to_str().unwrap().to_owned();
    requests
        .lock()
        .unwrap()
        .insert((uri.path().to_owned(), token));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn exports_the_chosen_telemetry_with_a_token() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let requests = Requests::default();
    let collector = serve(
        Router::new()
            .fallback(record)
            .with_state(Arc::clone(&requests)),
    )
    .await;
    let server = ServerConfig::new(&database, &receiver)
        .set("OTEL_ENABLED", true)
        .set("OTEL_HEADERS", "x-sentry-auth=sentry%20sentry_key=abc")
        .set_standard(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            format!("{collector}/api/7/integration/otlp"),
        )
        .set_standard("OTEL_METRICS_EXPORTER", "none")
        .start()
        .await;
    let client = server.client();
    let id = client.upload(&upload_request(FILE), FILE).await;
    client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    // Stopping exports what is left.
    server.stop();

    let expected = ["logs", "traces"].map(|kind| {
        (
            format!("/api/7/integration/otlp/v1/{kind}"),
            "sentry sentry_key=abc".to_owned(),
        )
    });
    assert_eq!(*requests.lock().unwrap(), BTreeSet::from(expected));
}

/// Also of the jobs, although no node runs them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn a_node_for_the_api_exports_the_waiting_work_of_all() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let exported = Arc::new(Mutex::new(Vec::new()));
    let collect = async |State(exported): State<Arc<Mutex<Vec<u8>>>>, body: Bytes| {
        exported.lock().unwrap().extend(body);
    };
    let router = Router::new().fallback(collect);
    let collector = serve(router.with_state(Arc::clone(&exported))).await;
    let server = ServerConfig::new(&database, &receiver)
        .set("ROLE", "api")
        .set("OTEL_ENABLED", true)
        .set_standard("OTEL_EXPORTER_OTLP_ENDPOINT", collector)
        .set_standard("OTEL_TRACES_EXPORTER", "none")
        .set_standard("OTEL_LOGS_EXPORTER", "none")
        .set_standard("OTEL_METRIC_EXPORT_INTERVAL", 100)
        .start()
        .await;
    let expected = [
        "sous_files.queue.size",
        "sous_files.queue.oldest.age",
        "sous_files.event.pending",
        "checks",
        "jobs",
        "deletions",
        "deliveries",
        SEAWEEDFS.alias,
        "image",
        "video",
    ];
    // Protobuf has names as they are.
    eventually("the waiting work", async || {
        let exported = String::from_utf8_lossy(&exported.lock().unwrap()).into_owned();
        let is_exported = expected.iter().all(|name| exported.contains(name));
        is_exported.then_some(())
    })
    .await;
    server.stop();
}
