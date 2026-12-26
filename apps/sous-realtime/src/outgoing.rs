//! What all requests share that the server itself sends: to the backend, to an identity provider and
//! to a collector.

use std::{
    mem,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use axum::http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use reqwest::{Client, ClientBuilder, Response, StatusCode, Url, redirect::Policy};
use tokio::time::Instant;
use uuid::Uuid;

use crate::telemetry::current_traceparent;

/// What the server calls itself.
const SENDER: &str = concat!("sous-realtime/", env!("CARGO_PKG_VERSION"));

/// The largest answer that is read.
const MAX_ANSWER_BYTES: usize = 1024 * 1024;

/// Why there is no useful answer. It can be logged, because it contains nothing of the request.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("unexpected status {0}")]
    Status(StatusCode),
    #[error("an answer of more than {MAX_ANSWER_BYTES} bytes")]
    TooLarge,
    #[error("{0}")]
    Http(String),
}

impl From<reqwest::Error> for RequestError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(describe(error))
    }
}

/// Starts to build a client that stays with the configured host, which the headers and the contents
/// of the requests are for.
pub fn client() -> ClientBuilder {
    Client::builder()
        .user_agent(SENDER)
        .redirect(Policy::none())
}

/// Reads a URL to which the server can send requests.
pub fn http_url(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// The headers of a request with JSON that continues the current trace.
pub fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(trace) = current_traceparent().and_then(|trace| trace.parse().ok()) {
        headers.insert("traceparent", trace);
    }
    headers
}

pub async fn read_body(mut response: Response) -> Result<Vec<u8>, RequestError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Err(RequestError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Names all causes of an error, but not the URL, which can contain a secret.
pub fn describe(error: reqwest::Error) -> String {
    format!("{:#}", anyhow::Error::new(error.without_url()))
}

/// Returns half to one and a half times the duration, so that nodes that had to wait for the same do not
/// all try again at the same moment.
pub fn vary(duration: Duration) -> Duration {
    let part = f32::from(Uuid::new_v4().as_bytes()[0]) / f32::from(u8::MAX);
    duration.mul_f32(0.5 + part)
}

/// Lets something be logged only once in a while. A host that is down fails for every request.
#[derive(Debug)]
pub struct Throttle {
    interval: Duration,
    state: Mutex<ThrottleState>,
}

#[derive(Debug, Default)]
struct ThrottleState {
    passed_at: Option<Instant>,
    held_back: u64,
}

impl Throttle {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            state: Mutex::default(),
        }
    }

    /// Returns how many calls were held back since the last one that passed, or `None` when this
    /// one is held back too.
    pub fn pass(&self) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let is_recent = |time: Instant| time.elapsed() < self.interval;
        if state.passed_at.is_some_and(is_recent) {
            state.held_back += 1;
            return None;
        }
        state.passed_at = Some(Instant::now());
        Some(mem::take(&mut state.held_back))
    }
}
