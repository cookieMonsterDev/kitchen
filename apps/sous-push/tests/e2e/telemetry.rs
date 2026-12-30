//! Metrics, logs and traces that go to a collector.

use std::sync::{Arc, Mutex};

use axum::{Router, body::Bytes, extract::State};
use serde_json::json;

use crate::support::{
    ANN, CONTENT_MARKER, Database, Providers, ServerConfig, USER_MARKER, WebhookReceiver, android,
    eventually, ipad, message_to, serve, url_of, with,
};

type Exported = Arc<Mutex<Vec<u8>>>;

async fn collect(State(exported): State<Exported>, body: Bytes) {
    exported.lock().unwrap().extend(body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exports_what_a_node_does_but_not_for_whom() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let exported = Exported::default();
    let router = Router::new().fallback(collect);
    let port = serve(router.with_state(Arc::clone(&exported))).await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .set("OTEL_ENABLED", true)
        .set_standard("OTEL_EXPORTER_OTLP_ENDPOINT", url_of(port))
        .set_standard("OTEL_METRIC_EXPORT_INTERVAL", 100)
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(ANN, "tablet", &android(1)).await;
    api.register(ANN, "browser", &providers.browser(1)).await;
    let id = api
        .send(&with(message_to(ANN), json!({ "urgency": "urgent" })))
        .await;
    api.finished(&id).await;
    api.deliver(&message_to("bob-user-marker")).await;

    let expected = [
        "http.server.request.duration",
        "sous_push.message.accepted",
        "sous_push.delivery.finished",
        "sous_push.delivery.queue.duration",
        "sous_push.provider.request.duration",
        "sous_push.provider.connections",
        "sous_push.device.registered",
        "sous_push.memory.used",
        "sous_push.store.commit.duration",
        "sous_push.webhook.request.duration",
        "no_device",
        "web_push",
    ];
    // Protobuf has texts as they are.
    let text = || String::from_utf8_lossy(&exported.lock().unwrap()).into_owned();
    eventually("all metrics", async || {
        let text = text();
        let missing = expected.iter().find(|name| !text.contains(*name));
        missing.is_none().then_some(())
    })
    .await;
    // Stopping exports what is left.
    server.stop();
    let text = text().to_lowercase();
    for secret in [
        CONTENT_MARKER,
        USER_MARKER,
        "facade",
        "/device-",
        id.as_str(),
    ] {
        assert!(!text.contains(secret), "{secret} was exported");
    }
}
