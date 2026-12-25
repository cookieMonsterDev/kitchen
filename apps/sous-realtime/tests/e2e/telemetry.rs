//! What a server exports by the time it has stopped, to a collector below a path of its own.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Uri},
};
use serde_json::json;

use crate::support::{API_KEY, CONTENT_MARKER, Client, ServerConfig, serve};

/// The bodies of all requests by their path.
type Exports = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

async fn record(State(exports): State<Exports>, uri: Uri, headers: HeaderMap, body: Bytes) {
    // The marker also makes the output of the server be searched for the token.
    assert_eq!(headers["x-token"], format!("{CONTENT_MARKER} token"));
    let mut exports = exports.lock().unwrap();
    let bodies = exports.entry(uri.path().to_owned()).or_default();
    bodies.extend_from_slice(&body);
}

/// Runs a server with these variables, uses it, and returns what it exported.
async fn exports_of(variables: &[(&str, &str)]) -> BTreeMap<String, String> {
    let exports = Exports::default();
    let router = Router::new()
        .fallback(record)
        .with_state(Arc::clone(&exports));
    let collector = serve(router).await;
    let config = ServerConfig::new()
        .set("OTEL_HEADERS", format!("x-token={CONTENT_MARKER}%20token"))
        .set_standard("OTEL_EXPORTER_OTLP_ENDPOINT", format!("{collector}/otlp"));
    let set = |config: ServerConfig, (name, value): &(&str, &str)| config.set_standard(name, value);
    let server = variables.iter().fold(config, set).start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    let publication = json!({ "channel": "news", "data": CONTENT_MARKER });
    server.call("publish", publication).await;
    client.publication().await;
    drop(client);
    server.stop();

    let exports = std::mem::take(&mut *exports.lock().unwrap());
    let text = |body: Vec<u8>| String::from_utf8_lossy(&body).into_owned();
    let exports = exports.into_iter().map(|(path, body)| (path, text(body)));
    exports.collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exports_what_is_left_when_it_stops() {
    let exports = exports_of(&[("SOUS_REALTIME_OTEL_ENABLED", "true")]).await;
    let kinds: Vec<_> = exports.keys().map(String::as_str).collect();
    assert_eq!(
        kinds,
        ["/otlp/v1/logs", "/otlp/v1/metrics", "/otlp/v1/traces"]
    );
    for (kind, text) in [
        // The last message that it logs.
        ("logs", "stopped"),
        ("metrics", "sous_realtime.connection.count"),
        ("metrics", "http.server.request.duration"),
        ("traces", "POST /api/publish"),
    ] {
        assert!(
            exports[&format!("/otlp/v1/{kind}")].contains(text),
            "{text}"
        );
    }
    for (kind, body) in exports {
        for private in [API_KEY, CONTENT_MARKER, "news"] {
            assert!(!body.contains(private), "{kind} contains {private}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exports_only_what_is_turned_on() {
    let variables = [
        ("SOUS_REALTIME_OTEL_ENABLED", "true"),
        ("OTEL_TRACES_EXPORTER", "none"),
        ("OTEL_LOGS_EXPORTER", "none"),
    ];
    let (some, nothing) = tokio::join!(exports_of(&variables), exports_of(&[]));
    assert_eq!(some.keys().collect::<Vec<_>>(), ["/otlp/v1/metrics"]);
    assert!(nothing.is_empty(), "{:?}", nothing.keys());
}
