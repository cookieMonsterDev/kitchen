use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header::LOCATION},
    response::{IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use serde_json::Value;
use sha2::Sha256;
use tokio::{
    net::TcpListener,
    sync::watch,
    time::{sleep, timeout},
};

use super::{PATIENCE, server::is_image_tested};

/// Signs the webhooks of every server, unless a test sets others.
pub const WEBHOOK_SECRET: &str = "whsec_ZTJlLXdlYmhvb2stc2VjcmV0LTAwMDEtb2xk";

/// How the text of every webhook secret starts. Base64 encodes 3 bytes at a time and this has 18, so
/// the secrets start alike too.
const WEBHOOK_SECRET_TEXT: &str = "e2e-webhook-secret";

/// What every webhook secret of the tests contains.
pub fn webhook_secret_marker() -> String {
    BASE64_STANDARD.encode(WEBHOOK_SECRET_TEXT)
}

/// Standard Webhooks tells receivers to reject older requests.
const MAX_AGE_SECONDS: i64 = 5 * 60;

/// Records what a server delivers. Each request must carry a signature by its secret.
pub struct WebhookReceiver {
    pub url: String,
    pub secret: String,
    /// How long to wait for an event.
    pub patience: Duration,
    shared: Arc<Shared>,
}

struct Shared {
    secret: String,
    tries: watch::Sender<Vec<Try>>,
    reply: Mutex<Reply>,
    /// Why requests could not be verified.
    problems: Mutex<Vec<String>>,
}

#[derive(Clone, Debug)]
pub struct Try {
    pub event_id: String,
    pub path: String,
    pub headers: HeaderMap,
    /// As received.
    pub body: String,
    pub event: Value,
}

/// How the receiver answers.
#[derive(Clone)]
pub struct Reply {
    status: StatusCode,
    location: Option<String>,
    delay: Duration,
}

impl Reply {
    pub fn status(status: StatusCode) -> Self {
        Self {
            status,
            location: None,
            delay: Duration::ZERO,
        }
    }

    pub fn accept() -> Self {
        Self::status(StatusCode::NO_CONTENT)
    }

    pub fn accept_after(delay: Duration) -> Self {
        Self {
            delay,
            ..Self::accept()
        }
    }

    pub fn redirect(location: &str) -> Self {
        Self {
            location: Some(location.to_owned()),
            ..Self::status(StatusCode::TEMPORARY_REDIRECT)
        }
    }
}

impl WebhookReceiver {
    /// Starts a receiver that accepts everything, with the secret [`WEBHOOK_SECRET`].
    pub async fn start() -> Self {
        Self::with_secret(WEBHOOK_SECRET.to_owned()).await
    }

    /// Like [`Self::start`], with a secret of this service.
    pub async fn start_for(service: &str) -> Self {
        let text = format!("{WEBHOOK_SECRET_TEXT}-of-{service}");
        Self::with_secret(format!("whsec_{}", BASE64_STANDARD.encode(text))).await
    }

    async fn with_secret(secret: String) -> Self {
        let shared = Arc::new(Shared {
            secret: secret.clone(),
            tries: watch::Sender::default(),
            reply: Mutex::new(Reply::accept()),
            problems: Mutex::default(),
        });
        let router = Router::new()
            .fallback(receive)
            .with_state(Arc::clone(&shared));
        let url = format!("{}/webhooks", serve(router).await);
        Self {
            url,
            secret,
            patience: PATIENCE,
            shared,
        }
    }

    /// Answers all later requests like this.
    pub fn reply_with(&self, reply: Reply) {
        *self.shared.reply.lock().unwrap() = reply;
    }

    /// Everything received so far, repeated tries included.
    pub fn received(&self) -> Vec<Try> {
        self.shared.tries.borrow().clone()
    }

    /// Waits for an event of this type about this upload.
    pub async fn first_try(&self, upload_id: &str, event_type: &str) -> Try {
        self.tries(upload_id, event_type, 1).await.remove(0)
    }

    /// Waits until an event of this type about this upload has arrived `count` times.
    pub async fn tries(&self, upload_id: &str, event_type: &str, count: usize) -> Vec<Try> {
        let select = |tries: &[Try]| -> Vec<Try> {
            let is_wanted = |received: &&Try| {
                received.event["type"] == event_type
                    && received.event["data"]["upload"]["id"] == upload_id
            };
            tries.iter().filter(is_wanted).cloned().collect()
        };
        let mut tries = self.shared.tries.subscribe();
        let wait = tries.wait_for(|tries| select(tries).len() >= count);
        match timeout(self.patience, wait).await {
            Ok(tries) => select(&tries.unwrap()),
            Err(_) => panic!("{event_type} of {upload_id} did not arrive {count} times"),
        }
    }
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

impl Try {
    #[track_caller]
    pub fn header(&self, name: &str) -> &str {
        self.headers[name].to_str().unwrap()
    }

    /// The signature this request should have with `secret`, as Standard Webhooks
    /// describes it.
    pub fn signature_by(&self, secret: &str) -> String {
        let key = BASE64_STANDARD
            .decode(secret.strip_prefix("whsec_").unwrap())
            .unwrap();
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        let timestamp = self.header("webhook-timestamp");
        mac.update(format!("{}.{timestamp}.{}", self.event_id, self.body).as_bytes());
        let signature = BASE64_STANDARD.encode(mac.finalize().into_bytes());
        format!("v1,{signature}")
    }

    fn verify(&self, secret: &str) -> Result<(), String> {
        let sent_at: i64 = self
            .header("webhook-timestamp")
            .parse()
            .map_err(|_| "webhook-timestamp is not a number".to_owned())?;
        if (Timestamp::now().as_second() - sent_at).abs() > MAX_AGE_SECONDS {
            return Err(format!("{} has the time {sent_at}", self.event_id));
        }
        let expected = self.signature_by(secret);
        let mut signatures = self.header("webhook-signature").split(' ');
        if !signatures.any(|signature| signature == expected) {
            return Err(format!("{} has no valid signature", self.event_id));
        }
        Ok(())
    }
}

/// Serves `router` where the server under test can reach it, and returns the URL.
pub async fn serve(router: Router) -> String {
    let (listener, url) = listen().await;
    tokio::spawn(async { axum::serve(listener, router).await });
    url
}

/// Listens where the server under test can connect, and returns the URL too.
pub async fn listen() -> (TcpListener, String) {
    // A container cannot reach the loopback interface of a Linux host.
    let (address, host) = if is_image_tested() {
        (Ipv4Addr::UNSPECIFIED, "host.docker.internal")
    } else {
        (Ipv4Addr::LOCALHOST, "127.0.0.1")
    };
    let listener = TcpListener::bind((address, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, format!("http://{host}:{port}"))
}

async fn receive(
    State(shared): State<Arc<Shared>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let received = match read(&uri, headers, &body, &shared.secret) {
        Ok(received) => received,
        Err(problem) => {
            shared.problems.lock().unwrap().push(problem);
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    let reply = shared.reply.lock().unwrap().clone();
    shared.tries.send_modify(|tries| tries.push(received));
    sleep(reply.delay).await;
    match reply.location {
        Some(location) => (reply.status, [(LOCATION, location)]).into_response(),
        None => reply.status.into_response(),
    }
}

fn read(uri: &Uri, headers: HeaderMap, body: &[u8], secret: &str) -> Result<Try, String> {
    for name in ["webhook-id", "webhook-timestamp", "webhook-signature"] {
        let is_text = headers
            .get(name)
            .is_some_and(|value| value.to_str().is_ok());
        if !is_text {
            return Err(format!("a request to {uri} has no usable {name}"));
        }
    }
    let body = String::from_utf8(body.to_vec()).map_err(|error| error.to_string())?;
    let received = Try {
        event_id: headers["webhook-id"].to_str().unwrap().to_owned(),
        path: uri.path().to_owned(),
        event: serde_json::from_str(&body).map_err(|error| error.to_string())?,
        headers,
        body,
    };
    received.verify(secret)?;
    Ok(received)
}
