use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use aws_lc_rs::hmac::{HMAC_SHA256, Key, sign};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header::LOCATION},
    response::{IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use jiff::Timestamp;
use serde_json::Value;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};

use super::{Gate, PATIENCE, host, list, listen};

/// The start of the text of each secret. It has 18 bytes, so the secrets start alike in Base64 too.
const SECRET_TEXT: &str = "e2e-webhook-secret";

/// Standard Webhooks tells receivers to reject older requests.
const MAX_AGE_SECONDS: i64 = 5 * 60;

/// Also those that a webhook gets only when it asks for them.
pub const ALL_EVENTS: &[&str] = &["message.*", "device.*", "provider.*", "user.*"];

/// What each secret contains.
pub fn secret_marker() -> String {
    BASE64_STANDARD.encode(SECRET_TEXT)
}

/// Records the event batches that a server sends. A batch with a wrong signature, and one that changes
/// between two tries, fails the test at its end.
pub struct WebhookReceiver {
    /// A test can close it.
    pub gate: Gate,
    pub secret: String,
    shared: Arc<Shared>,
}

struct Shared {
    key: Vec<u8>,
    batches: watch::Sender<Vec<Batch>>,
    reply: Mutex<Reply>,
    problems: Mutex<Vec<String>>,
}

/// One try of an event batch.
#[derive(Clone, Debug)]
pub struct Batch {
    pub id: String,
    pub body: String,
    pub events: Vec<Value>,
}

/// How the receiver answers.
#[derive(Clone)]
pub struct Reply {
    status: StatusCode,
    headers: Vec<(&'static str, String)>,
    delay: Duration,
}

impl Reply {
    pub fn status(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap(),
            headers: Vec::new(),
            delay: Duration::ZERO,
        }
    }

    pub fn accept_after(delay: Duration) -> Self {
        Self {
            delay,
            ..Self::status(204)
        }
    }

    pub fn redirect(location: &str) -> Self {
        Self {
            headers: vec![(LOCATION.as_str(), location.to_owned())],
            ..Self::status(307)
        }
    }
}

impl WebhookReceiver {
    /// Accepts everything until it is told otherwise.
    pub async fn start() -> Self {
        Self::start_as("main").await
    }

    /// The same with a secret of this webhook.
    pub async fn start_as(name: &str) -> Self {
        let key = format!("{SECRET_TEXT}-of-{name}").into_bytes();
        let secret = format!("whsec_{}", BASE64_STANDARD.encode(&key));
        let shared = Arc::new(Shared {
            key,
            batches: watch::Sender::default(),
            reply: Mutex::new(Reply::status(204)),
            problems: Mutex::default(),
        });
        let router = Router::new()
            .fallback(receive)
            .with_state(Arc::clone(&shared));
        let port = serve(router).await;
        Self {
            gate: Gate::to(port).await,
            secret,
            shared,
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}/push-events", self.gate.address())
    }

    /// Answers all later requests like this.
    pub fn reply_with(&self, reply: Reply) {
        *self.shared.reply.lock().unwrap() = reply;
    }

    /// All tries so far.
    pub fn batches(&self) -> Vec<Batch> {
        self.shared.batches.borrow().clone()
    }

    /// The events of this type so far. An event of a repeated batch counts once.
    pub fn events(&self, kind: &str) -> Vec<Value> {
        events(&self.shared.batches.borrow(), kind)
    }

    /// Waits for the data of an event of this type about this message.
    pub async fn event_of(&self, message_id: &str, kind: &str) -> Value {
        self.event(kind, |data| data["id"] == message_id).await
    }

    /// Waits for the data of an event of this type that a test looks for.
    pub async fn event(&self, kind: &str, is_wanted: impl Fn(&Value) -> bool) -> Value {
        let find = |batches: &[Batch]| {
            let events = events(batches, kind).into_iter();
            events
                .map(|event| event["data"].clone())
                .find(|data| is_wanted(data))
        };
        let mut batches = self.shared.batches.subscribe();
        let found = batches.wait_for(|batches| find(batches).is_some());
        match timeout(PATIENCE, found).await {
            Ok(batches) => find(&batches.unwrap()).unwrap(),
            Err(_) => panic!("no {kind} came, only {:?}", self.batches()),
        }
    }

    /// Waits until a batch was tried so often.
    pub async fn tries(&self, count: usize) -> Vec<Batch> {
        let mut batches = self.shared.batches.subscribe();
        let enough = batches.wait_for(|batches| {
            let is_same = |batch: &Batch| batch.id == batches[0].id;
            batches.iter().filter(|batch| is_same(batch)).count() >= count
        });
        let batches = timeout(PATIENCE, enough).await.expect("too few tries");
        let batches = batches.unwrap();
        let first = &batches[0].id;
        let tries = batches.iter().filter(|batch| batch.id == *first);
        tries.cloned().collect()
    }
}

fn events(batches: &[Batch], kind: &str) -> Vec<Value> {
    let first_tries = batches.iter().enumerate().filter(|(index, batch)| {
        let earlier = &batches[..*index];
        earlier.iter().all(|earlier| earlier.id != batch.id)
    });
    let events = first_tries.flat_map(|(_, batch)| &batch.events);
    events
        .filter(|event| event["type"] == kind)
        .cloned()
        .collect()
}

impl Drop for WebhookReceiver {
    fn drop(&mut self) {
        let problems = self.shared.problems.lock().unwrap();
        if problems.is_empty() {
            return;
        }
        if thread::panicking() {
            eprintln!("problems with webhooks: {problems:?}");
        } else {
            panic!("problems with webhooks: {problems:?}");
        }
    }
}

/// Serves `router` for the server under test, and returns the port.
pub async fn serve(router: Router) -> u16 {
    let (listener, port) = listen().await;
    tokio::spawn(async { axum::serve(listener, router).await });
    port
}

/// The URL of a port of [`serve`].
pub fn url_of(port: u16) -> String {
    format!("http://{}:{port}", host())
}

async fn receive(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Bytes) -> Response {
    let batch = match read(&headers, &body, &shared.key) {
        Ok(batch) => batch,
        Err(problem) => {
            shared.problems.lock().unwrap().push(problem);
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    let reply = shared.reply.lock().unwrap().clone();
    shared.batches.send_modify(|batches| {
        let mut earlier = batches.iter().filter(|earlier| earlier.id == batch.id);
        if earlier.any(|earlier| earlier.body != batch.body) {
            let problem = format!("{} has another body than before", batch.id);
            shared.problems.lock().unwrap().push(problem);
        }
        batches.push(batch);
    });
    sleep(reply.delay).await;
    let mut response = reply.status.into_response();
    for (name, value) in reply.headers {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

/// Checks the signature as Standard Webhooks describes it.
fn read(headers: &HeaderMap, body: &[u8], key: &[u8]) -> Result<Batch, String> {
    let header = |name: &str| {
        let value = headers.get(name).and_then(|value| value.to_str().ok());
        value.ok_or_else(|| format!("no usable {name}"))
    };
    let id = header("webhook-id")?;
    let sent_at = header("webhook-timestamp")?;
    let body = std::str::from_utf8(body).map_err(|error| error.to_string())?;
    let age = Timestamp::now().as_second() - sent_at.parse::<i64>().unwrap_or_default();
    if age.abs() > MAX_AGE_SECONDS {
        return Err(format!("{id} has the time {sent_at}"));
    }
    let signed = format!("{id}.{sent_at}.{body}");
    let signature = sign(&Key::new(HMAC_SHA256, key), signed.as_bytes());
    let expected = format!("v1,{}", BASE64_STANDARD.encode(signature));
    let mut signatures = header("webhook-signature")?.split(' ');
    if !signatures.any(|signature| signature == expected) {
        return Err(format!("{id} has no valid signature"));
    }
    let content: Value = serde_json::from_str(body).map_err(|error| error.to_string())?;
    if content["type"] != "batch" || content["data"]["events"].as_array().is_none() {
        return Err(format!("{id} is no batch of events"));
    }
    Ok(Batch {
        id: id.to_owned(),
        body: body.to_owned(),
        events: list(&content["data"]["events"]).to_vec(),
    })
}
