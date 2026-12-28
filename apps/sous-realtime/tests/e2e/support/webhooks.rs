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
use serde_json::Value;
use tokio::sync::Notify;

use super::{PATIENCE, ServerConfig, seconds_from_now, serve, wait_at_most, wait_until};

/// Keys of the length that Standard Webhooks asks for.
const NEW_KEY: [u8; 32] = [1; 32];
const OLD_KEY: [u8; 24] = [2; 24];

const NAMESPACES: &str = "[default]
    subscribe = \"everyone\"
    webhooks = true
    empty_delay = \"2s\"
    [quiet]
    subscribe = \"everyone\"";

/// A backend that learns about channels and users, with the events that it has taken.
#[derive(Clone, Default)]
pub struct WebhookBackend {
    pub events: Arc<Mutex<Vec<Value>>>,
    /// Requests that it does not take first, the last one before the others.
    pub failures: Arc<Mutex<Vec<Failure>>>,
}

pub struct Failure {
    /// With the seconds that the server is asked to wait.
    answer: (StatusCode, [(HeaderName, u64); 1]),
    /// The request gets its answer only when this comes.
    pub signal: Option<Arc<Notify>>,
}

pub fn failure(status: StatusCode, seconds: u64) -> Failure {
    Failure {
        answer: (status, [(RETRY_AFTER, seconds)]),
        signal: None,
    }
}

impl WebhookBackend {
    /// A configuration with which it learns about everything outside the namespace `quiet`.
    pub async fn start(&self) -> ServerConfig {
        let router = Router::new().route("/events", post(receive));
        let url = serve(router.with_state(self.clone())).await;
        let secret = |key: &[u8]| format!("whsec_{}", BASE64_STANDARD.encode(key));
        ServerConfig::new()
            .set("NAMESPACES", NAMESPACES)
            .set("STATUSES", "ready,busy")
            .set("STATUS_WEBHOOKS", true)
            .set("STATUS_OFFLINE_DELAY_SECONDS", 1)
            // The clients of these tests do not answer pings.
            .set("PING_INTERVAL_SECONDS", 600)
            .set("WEBHOOK_URL", format!("{url}/events"))
            .set(
                "WEBHOOK_SECRETS",
                format!("{} {}", secret(&NEW_KEY), secret(&OLD_KEY)),
            )
    }

    pub async fn has_failed(&self) {
        let has_failed = async || self.failures.lock().unwrap().is_empty();
        wait_until("no failure is left", has_failed).await;
    }

    /// The types of the events about each channel and user so far.
    pub fn types(&self) -> BTreeMap<String, Vec<String>> {
        let mut types = BTreeMap::<_, Vec<_>>::new();
        for event in &*self.events.lock().unwrap() {
            let data = &event["data"];
            let subject = data["channel"].as_str().or(data["id"].as_str()).unwrap();
            let r#type = event["type"].as_str().unwrap().to_owned();
            types.entry(subject.to_owned()).or_default().push(r#type);
        }
        types
    }

    /// Waits until these are the types of the events about each channel and user.
    pub async fn learns(&self, expected: &[(&str, &[&str])]) {
        self.learns_within(PATIENCE, expected).await;
    }

    /// Like [`Self::learns`], for what takes longer.
    pub async fn learns_within(&self, time: Duration, expected: &[(&str, &[&str])]) {
        let expected = expected.iter().map(|(subject, types)| {
            let types = types.iter().map(|r#type| (*r#type).to_owned());
            ((*subject).to_owned(), types.collect())
        });
        let expected = expected.collect();
        wait_at_most(time, "told", async || self.types() == expected).await;
    }
}

async fn receive(
    State(backend): State<WebhookBackend>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
