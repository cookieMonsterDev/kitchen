//! The server API, with the paths, fields and codes of Centrifugo's HTTP API.

mod calls;
mod pattern;
mod requests;
#[cfg(test)]
mod tests;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, State},
    http::{HeaderMap, Request, StatusCode, header::AUTHORIZATION, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use futures_util::future::join_all;
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::{
    codes::ClientError,
    config::{ApiKey, ApiKeys, ApiMethod, SecretHash},
    node::Node,
    protocol::ErrorReply,
    telemetry::Telemetry,
};
use calls::{Answer, KeyedNode};
use requests::{BatchRequest, Command, MAX_CHANNELS};

/// Calls of one batch that are made at the same time. Each can have a large answer.
const MAX_CALLS_AT_ONCE: usize = 8;

#[derive(Clone)]
pub struct Api {
    pub router: Router,
    keys: Arc<ApiKeys>,
}

impl Api {
    pub fn new(node: Arc<Node>, keys: ApiKeys, telemetry: &Telemetry) -> Self {
        let mut server_api = Router::new().route("/api/batch", post(batch));
        for method in ApiMethod::ALL {
            let answer = move |node, caller, body| answer(method, node, caller, body);
            server_api = server_api.route(&format!("/api/{}", method.name()), post(answer));
        }
        let max_bytes = node.config.limits.api_request_bytes.get();
        let server_api = server_api.layer(DefaultBodyLimit::max(max_bytes));
        let router = telemetry
            .record_requests(server_api)
            .route("/health/live", get(async || StatusCode::OK))
            .route("/health/ready", get(async || StatusCode::OK))
            .with_state(node);
        Self {
            router,
            keys: Arc::new(keys),
        }
    }

    /// Whether the request has a valid key. The router lets no other request through to the server
    /// API, and none for which this was not called.
    pub fn authorize<B>(&self, request: &mut Request<B>) -> bool {
        let key = key_of(request.headers()).and_then(|key| {
            let hash: SecretHash = Sha256::digest(key).into();
            self.keys.get(&hash)
        });
        if let Some(key) = key {
            request.extensions_mut().insert(Arc::clone(key));
        }
        key.is_some()
    }
}

fn key_of(headers: &HeaderMap) -> Option<&[u8]> {
    if let Some(key) = headers.get("x-api-key") {
        return Some(key.as_bytes());
    }
    let (scheme, key) = headers.get(AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("apikey")
        .then_some(key.as_bytes())
}

/// The key of the request, and how the backend wants to learn about errors.
struct Caller {
    key: Arc<ApiKey>,
    /// Whether an error sets the status of the response, instead of being a part of its body.
    wants_status: bool,
}

/// Refuses a request that [`Api::authorize`] did not mark, before its body is read.
impl<S: Sync> FromRequestParts<S> for Caller {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, StatusCode> {
        let key = parts.extensions.remove().ok_or(StatusCode::UNAUTHORIZED)?;
        let mode = parts.headers.get("x-centrifugo-error-mode");
        Ok(Self {
            key,
            wants_status: mode.is_some_and(|mode| mode == "transport"),
        })
    }
}

async fn answer(
    method: ApiMethod,
    State(node): State<Arc<Node>>,
    caller: Caller,
    body: Bytes,
) -> Response {
    let Ok(call) = requests::read(method, &body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let keyed = KeyedNode {
        node: &node,
        key: &caller.key,
    };
    let result = match call {
        Some(call) => keyed.call(method, call).await,
        None => Err(ClientError::BAD_REQUEST),
    };
    match result {
        Err(error) if caller.wants_status => {
            (status_of(&error), Json(ErrorReply::from(error))).into_response()
        }
        result => {
            let name = "result";
            Json(Answer { name, result }).into_response()
        }
    }
}

/// The statuses that Centrifugo documents, where they are not 500. It has none for
/// `PERMISSION_DENIED`, which only a limited key gets.
static STATUSES: [(ClientError, StatusCode); 7] = [
    (ClientError::UNKNOWN_CHANNEL, StatusCode::NOT_FOUND),
    (ClientError::METHOD_NOT_FOUND, StatusCode::NOT_FOUND),
    (ClientError::PERMISSION_DENIED, StatusCode::FORBIDDEN),
    (ClientError::BAD_REQUEST, StatusCode::BAD_REQUEST),
    (ClientError::NOT_AVAILABLE, StatusCode::BAD_REQUEST),
    (
        ClientError::TOO_MANY_REQUESTS,
        StatusCode::TOO_MANY_REQUESTS,
    ),
    (
        ClientError::UNRECOVERABLE_POSITION,
        StatusCode::RANGE_NOT_SATISFIABLE,
    ),
];

fn status_of(error: &ClientError) -> StatusCode {
    let known = STATUSES.iter().find(|(known, _)| known == error);
    known.map_or(StatusCode::INTERNAL_SERVER_ERROR, |(_, status)| *status)
}

#[derive(Serialize)]
struct BatchResult {
    /// In the order of the commands.
    replies: Vec<Answer<Box<RawValue>>>,
}

async fn batch(State(node): State<Arc<Node>>, caller: Caller, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<BatchRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let commands = request.commands.map_or_else(Vec::new, |list| list.0);
    if commands.iter().map(Command::channels).sum::<usize>() > MAX_CHANNELS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let keyed = KeyedNode {
        node: &node,
        key: &caller.key,
    };
    // What the answers take together. A short request can ask for the same large history many times.
    // An answer that exceeds the limit stays, because its call was made.
    let used_bytes = AtomicUsize::new(0);
    let max_bytes = node.config.limits.api_request_bytes.get();
    let mut calls = commands
        .into_iter()
        .map(async |Command(command)| match command {
            Some((method, _)) if used_bytes.load(Relaxed) >= max_bytes => Answer {
                name: method.name(),
                result: Err(ClientError::LIMIT_EXCEEDED),
            },
            Some((method, call)) => {
                let result = keyed.call(method, call).await;
                let len = result.as_ref().map_or(0, |answer| answer.get().len());
                used_bytes.fetch_add(len, Relaxed);
                let name = method.name();
                Answer { name, result }
            }
            None => Answer {
                name: "error",
                result: Err(ClientError::METHOD_NOT_FOUND),
            },
        });
    let at_once = match request.parallel {
        Some(true) => MAX_CALLS_AT_ONCE,
        _ => 1,
    };
    let mut replies = Vec::with_capacity(calls.len());
    while calls.len() > 0 {
        replies.extend(join_all(calls.by_ref().take(at_once)).await);
    }
    Json(BatchResult { replies }).into_response()
}
