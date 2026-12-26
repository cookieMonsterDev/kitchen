//! What all requests share that the server itself sends: to the backend, to an identity provider and
//! to a collector.

use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use reqwest::{ClientBuilder, Response, StatusCode, Url};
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
        Self::Http(kitchen_http::describe(error))
    }
}

/// Starts to build a client that says who sends its requests.
pub fn client() -> ClientBuilder {
    kitchen_http::client().user_agent(SENDER)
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

/// Returns half to one and a half times the duration, so that nodes that had to wait for the same do not
/// all try again at the same moment.
pub fn vary(duration: Duration) -> Duration {
    let part = f32::from(Uuid::new_v4().as_bytes()[0]) / f32::from(u8::MAX);
    duration.mul_f32(0.5 + part)
}
