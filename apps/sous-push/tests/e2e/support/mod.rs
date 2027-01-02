//! What the tests need around the server: databases, simulated providers, a webhook receiver and
//! clients of the API. None of it shares code with the server.

mod api;
mod database;
mod devices;
mod gate;
mod providers;
mod server;
mod tokens;
mod webhook_receiver;

use std::{
    env,
    net::Ipv4Addr,
    time::{Duration, Instant},
};

use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::sleep};

pub use api::{Api, all_steps, device_path, message_path, only_delivery, steps, story, user_path};
pub use database::Database;
pub use devices::{
    android, apns_token, direct_device, fcm_token, harmonyos_device, harmonyos_token, hms_device,
    hms_token, ipad, iphone, on_apple_through_fcm, sandbox, ubuntu_touch_device,
    ubuntu_touch_token, wns_channel_token, wns_device, wns_device_on,
};
pub use gate::Gate;
pub use providers::Providers;
pub use server::{App, Feature, Server, ServerConfig, Signal, run_to_exit};
pub use tokens::{CLIENT_SECRET, client_token, es256_client_token};
pub use webhook_receiver::{ALL_EVENTS, Reply, WebhookReceiver, serve, url_of};

use crate::sim::behaviour::Answer;

/// How long a test waits for something that should happen.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Part of the content of each message and of each user ID, so that they are noticed in a log.
pub const CONTENT_MARKER: &str = "content-marker";
pub const USER_MARKER: &str = "user-marker";

pub const ANN: &str = "ann-user-marker";
pub const BOB: &str = "bob-user-marker";

pub fn is_image_tested() -> bool {
    image().is_some()
}

fn image() -> Option<String> {
    env::var("TEST_IMAGE").ok()
}

/// The name of this machine for the server under test. Docker Desktop has no network of the host, but
/// connects this name to services that listen only for the machine itself.
fn host() -> &'static str {
    if is_image_tested() && cfg!(target_os = "macos") {
        "host.docker.internal"
    } else {
        "127.0.0.1"
    }
}

/// Listens where the server under test can connect, and nobody else.
async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// A server with the usual configuration. It ends before what it needs, like all variables of one
/// `let`.
pub async fn start_server() -> (Database, Providers, WebhookReceiver, Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.start().await;
    (database, providers, receiver, server)
}

/// The answer of APNs after which a delivery waits.
pub fn unavailable() -> Answer {
    Answer::new(503).json(&json!({ "reason": "ServiceUnavailable" }))
}

/// A message to one user with nothing but a title and a text.
pub fn message_to(user: &str) -> Value {
    json!({
        "to": { "user": user },
        "title": format!("Title {CONTENT_MARKER}"),
        "text": format!("Text {CONTENT_MARKER}"),
    })
}

/// The same with these fields. `null` takes a field away.
pub fn with(mut body: Value, changes: Value) -> Value {
    let fields = body.as_object_mut().unwrap();
    for (name, value) in changes.as_object().unwrap() {
        fields.insert(name.clone(), value.clone());
    }
    fields.retain(|_, value| !value.is_null());
    body
}

/// Repeats `attempt` until it returns something.
pub async fn eventually<T>(expected: &str, attempt: impl AsyncFn() -> Option<T>) -> T {
    within(PATIENCE, expected, attempt).await
}

pub async fn within<T>(
    patience: Duration,
    expected: &str,
    attempt: impl AsyncFn() -> Option<T>,
) -> T {
    let deadline = Instant::now() + patience;
    loop {
        if let Some(result) = attempt().await {
            return result;
        }
        assert!(Instant::now() < deadline, "waited too long for {expected}");
        sleep(Duration::from_millis(20)).await;
    }
}

#[track_caller]
pub fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not a text: {value}"))
}

#[track_caller]
pub fn time(value: &Value) -> Timestamp {
    text(value).parse().unwrap()
}

#[track_caller]
pub fn list(value: &Value) -> &[Value] {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {value}"))
}
