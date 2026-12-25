//! What the backend learns without asking.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use aws_lc_rs::hmac;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderName, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use tokio::{sync::Notify, time::sleep};

use crate::support::{Client, ServerConfig, seconds_from_now, serve, token, wait_until};

/// Keys of the length that Standard Webhooks asks for.
const NEW_KEY: [u8; 32] = [1; 32];
const OLD_KEY: [u8; 24] = [2; 24];

const NAMESPACES: &str = "[default]
    subscribe = \"everyone\"
    webhooks = true
    empty_delay = \"2s\"
    [quiet]
    subscribe = \"everyone\"";

/// The backend, with the events that it has taken.
#[derive(Clone, Default)]
struct Backend {
    events: Arc<Mutex<Vec<Value>>>,
    /// Requests that it does not take first, the last one before the others.
    failures: Arc<Mutex<Vec<Failure>>>,
}

struct Failure {
    /// With the seconds that the server is asked to wait.
    answer: (StatusCode, [(HeaderName, u64); 1]),
    /// The request gets its answer only when this comes.
    signal: Option<Arc<Notify>>,
}

fn failure(status: StatusCode, seconds: u64) -> Failure {
    Failure {
        answer: (status, [(RETRY_AFTER, seconds)]),
        signal: None,
    }
}

impl Backend {
    /// A configuration in which the backend learns about channels and users.
    async fn start(&self) -> ServerConfig {
        let router = Router::new().route("/events", post(receive));
        let url = serve(router.with_state(self.clone())).await;
        let secret = |key: &[u8]| format!("whsec_{}", BASE64_STANDARD.encode(key));
        ServerConfig::new()
            .set("NAMESPACES", NAMESPACES)
            .set("STATUSES", "ready,busy")
            .set("STATUS_WEBHOOKS", true)
            .set("STATUS_OFFLINE_DELAY_SECONDS", 1)
            .set("WEBHOOK_URL", format!("{url}/events"))
            .set(
                "WEBHOOK_SECRETS",
                format!("{} {}", secret(&NEW_KEY), secret(&OLD_KEY)),
            )
    }

    async fn has_failed(&self) {
        let has_failed = async || self.failures.lock().unwrap().is_empty();
        wait_until("no failure is left", has_failed).await;
    }

    /// The types of the events about each channel and user so far.
    fn types(&self) -> BTreeMap<String, Vec<String>> {
        let mut types = BTreeMap::<_, Vec<_>>::new();
        for event in &*self.events.lock().unwrap() {
            let data = &event["data"];
            let subject = data["channel"].as_str().or(data["id"].as_str()).unwrap();
            let r#type = event["type"].as_str().unwrap().to_owned();
            types.entry(subject.to_owned()).or_default().push(r#type);
        }
        types
    }

    async fn learns(&self, expected: &[(&str, &[&str])]) {
        let expected = expected.iter().map(|(subject, types)| {
            let types = types.iter().map(|r#type| (*r#type).to_owned());
            ((*subject).to_owned(), types.collect())
        });
        let expected = expected.collect();
        wait_until("told", async || self.types() == expected).await;
    }
}

async fn receive(State(backend): State<Backend>, headers: HeaderMap, body: Bytes) -> Response {
    let header = |name: &str| headers[name].to_str().unwrap();
    assert_eq!(header("content-type"), "application/json");
    assert!(header("user-agent").starts_with("sous-realtime/"));
    let timestamp = header("webhook-timestamp");
    let is_recent = seconds_from_now(-10)..=seconds_from_now(1);
    assert!(is_recent.contains(&timestamp.parse().unwrap()));
    let content = [
        header("webhook-id").as_bytes(),
        timestamp.as_bytes(),
        &body[..],
    ]
    .join(&b'.');
    let signatures = [&NEW_KEY[..], &OLD_KEY].map(|key| {
        let key = hmac::Key::new(hmac::HMAC_SHA256, key);
        let signature = BASE64_STANDARD.encode(hmac::sign(&key, &content));
        format!("v1,{signature}")
    });
    assert_eq!(header("webhook-signature"), signatures.join(" "));

    let failure = backend.failures.lock().unwrap().pop();
    if let Some(Failure { answer, signal }) = failure {
        if let Some(signal) = signal {
            signal.notified().await;
        }
        return answer.into_response();
    }
    let mut batch: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(batch["type"], "batch");
    let mut events = backend.events.lock().unwrap();
    events.append(batch["data"]["events"].as_array_mut().unwrap());
    StatusCode::NO_CONTENT.into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_learns_which_channels_and_users_are_there() {
    let backend = Backend::default();
    let server = backend.start().await.start().await;
    let mut devices = Vec::new();
    for _ in 0..3 {
        let mut client = Client::connect_as(server.address(), "robot").await;
        client.subscribe("room").await;
        client.subscribe("quiet:1").await;
        devices.push(client);
    }
    let claims = json!({ "sub": "ghost", "hidden": true });
    let connect = json!({ "token": token(&claims) });
    let (ghost, _) = Client::connect_with(server.address(), connect).await;
    let online = &["user.online"][..];
    let occupied = &["channel.occupied"][..];
    let everybody = [("robot", online), ("ghost", online), ("room", occupied)];
    backend.learns(&everybody).await;

    // A moment without anybody is no news.
    let room = json!({ "channel": "room" });
    for client in &mut devices {
        client.result("unsubscribe", room.clone()).await;
    }
    sleep(Duration::from_secs(1)).await;
    devices[0].subscribe("room").await;
    devices.truncate(1);
    sleep(Duration::from_secs(3)).await;
    backend.learns(&everybody).await;

    drop((devices, ghost));
    let both = &["user.online", "user.offline"][..];
    backend
        .learns(&[
            ("robot", both),
            ("ghost", both),
            ("room", &["channel.occupied", "channel.empty"]),
        ])
        .await;
    let events = backend.events.lock().unwrap();
    let offline = events
        .iter()
        .filter(|event| event["type"] == "user.offline");
    for event in offline {
        let last_active = event["data"]["last_active"].as_i64().unwrap();
        assert!((seconds_from_now(-20)..=seconds_from_now(0)).contains(&last_active));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_backend_did_not_take_is_sent_again() {
    let backend = Backend::default();
    let failures = [
        failure(StatusCode::FOUND, 0),
        failure(StatusCode::BAD_REQUEST, 0),
        failure(StatusCode::SERVICE_UNAVAILABLE, 0),
    ];
    backend.failures.lock().unwrap().extend(failures);
    let server = backend.start().await.start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("room").await;
    backend.learns(&[("room", &["channel.occupied"])]).await;
    assert!(backend.failures.lock().unwrap().is_empty());

    // The backend may know that it is empty, although it has not said so.
    let failure = failure(StatusCode::INTERNAL_SERVER_ERROR, 0);
    backend.failures.lock().unwrap().push(failure);
    client
        .result("unsubscribe", json!({ "channel": "room" }))
        .await;
    backend.has_failed().await;
    client.subscribe("room").await;
    backend
        .learns(&[("room", &["channel.occupied", "channel.occupied"])])
        .await;
    let events = backend.events.lock().unwrap();
    let times: Vec<_> = events
        .iter()
        .map(|event| event["timestamp"].as_str().unwrap())
        .collect();
    assert!(times.is_sorted(), "{times:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_can_ask_for_more_time() {
    let backend = Backend::default();
    let failure = failure(StatusCode::TOO_MANY_REQUESTS, 4);
    backend.failures.lock().unwrap().push(failure);
    // Others do not know about it.
    let server = backend.start().await.on_one_node().start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("room").await;
    backend.has_failed().await;
    // Also for what happens now.
    client.subscribe("other").await;
    // Without the header, it would be sent again after at most 1.5 seconds.
    sleep(Duration::from_secs(3)).await;
    assert!(backend.types().is_empty());
    let occupied = &["channel.occupied"][..];
    backend
        .learns(&[("room", occupied), ("other", occupied)])
        .await;
}

/// Also when the server already waits because of the answer to another request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_can_ask_for_even_more_time() {
    let backend = Backend::default();
    let signal = Arc::new(Notify::new());
    let mut slow = failure(StatusCode::TOO_MANY_REQUESTS, 5);
    slow.signal = Some(Arc::clone(&signal));
    backend.failures.lock().unwrap().push(slow);
    let server = backend.start().await.on_one_node().start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("room").await;
    backend.has_failed().await;
    let quick = failure(StatusCode::TOO_MANY_REQUESTS, 2);
    backend.failures.lock().unwrap().push(quick);
    client.subscribe("other").await;
    backend.has_failed().await;
    // All others begin to wait for the two seconds.
    sleep(Duration::from_secs(1)).await;
    signal.notify_one();
    sleep(Duration::from_secs(4)).await;
    assert!(backend.types().is_empty());
    let occupied = &["channel.occupied"][..];
    backend
        .learns(&[("room", occupied), ("other", occupied)])
        .await;
}

/// Nobody else knows later that they are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_node_says_everything_before_it_stops() {
    let backend = Backend::default();
    let config = backend.start().await.in_memory();
    let delays = NAMESPACES.replace("2s", "1h");
    let config = config.set("NAMESPACES", delays);
    let server = config.set("STATUS_OFFLINE_DELAY_SECONDS", 3600);
    let server = server.start().await;
    let mut client = Client::connect_as(server.address(), "robot").await;
    client.subscribe("room").await;
    let (online, occupied) = (&["user.online"][..], &["channel.occupied"][..]);
    backend
        .learns(&[("robot", online), ("room", occupied)])
        .await;

    let stopped = tokio::task::spawn_blocking(move || server.stop());
    client.closed().await;
    stopped.await.unwrap();
    let user = &["user.online", "user.offline"][..];
    let channel = &["channel.occupied", "channel.empty"][..];
    backend.learns(&[("robot", user), ("room", channel)]).await;
}
