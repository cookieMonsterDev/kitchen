//! The server API. Except for the statuses, its paths, fields and codes are a contract, because the
//! server SDKs of Centrifugo use them.

mod calls;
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
    http::{
        HeaderMap, Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
        request::Parts,
    },
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesOrdered};
use kitchen_config::SecretHash;
use serde::Serialize;
use serde_json::{error::Category, value::RawValue};
use sha2::{Digest, Sha256};

use crate::{
    codes::ClientError,
    config::{ApiKey, ApiKeys, ApiMethod},
    node::Node,
    protocol::ErrorReply,
    telemetry::Telemetry,
};
use calls::{Answer, KeyedNode};
use requests::{BatchRequest, Command, MAX_CHANNELS};

/// Calls of one batch that are made at the same time, of which each can have a large answer. Also the
/// channels to which all broadcasts of a request publish at the same time.
const MAX_AT_ONCE: usize = 8;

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
            .route("/health/ready", get(is_ready))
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

async fn is_ready(State(node): State<Arc<Node>>) -> StatusCode {
    match node.is_ready() {
        true => StatusCode::OK,
        false => StatusCode::SERVICE_UNAVAILABLE,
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
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let reason = "the API key is missing or unknown";
        let key = parts.extensions.remove();
        let key = key.ok_or((StatusCode::UNAUTHORIZED, reason))?;
        let mode = parts.headers.get("x-centrifugo-error-mode");
        Ok(Self {
            key,
            wants_status: mode.is_some_and(|mode| mode == "transport"),
        })
    }
}

/// Says where the problem is. The text of the error itself can quote the request.
fn refuse(error: &serde_json::Error) -> Response {
    let problem = match error.classify() {
        Category::Data => "the method does not take this value, or not as many",
        Category::Io | Category::Syntax | Category::Eof => "the body is not valid JSON",
    };
    let (line, column) = (error.line(), error.column());
    let reason = format!("{problem}: line {line}, column {column}");
    (StatusCode::BAD_REQUEST, reason).into_response()
}

async fn answer(
    method: ApiMethod,
    State(node): State<Arc<Node>>,
    caller: Caller,
    body: Bytes,
) -> Response {
    let call = match requests::read(method, &body) {
        Ok(call) => call,
        Err(error) => return refuse(&error),
    };
    let keyed = KeyedNode {
        node: &node,
        key: &caller.key,
        channels_at_once: MAX_AT_ONCE,
    };
    let name = "result";
    let answer = match call {
        Some(call) => keyed.call(method, name, call).await,
        None => Err(ClientError::BAD_REQUEST),
    };
    match answer {
        Ok(answer) => {
            let headers = [(CONTENT_TYPE, "application/json")];
            (headers, String::from(Box::<str>::from(answer))).into_response()
        }
        Err(error) if caller.wants_status => {
            (status_of(&error), Json(ErrorReply::from(error))).into_response()
        }
        Err(error) => {
            let result = Err::<(), _>(error);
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
    replies: Vec<Reply>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Reply {
    Answer(Box<RawValue>),
    Error { error: ErrorReply },
}

async fn batch(State(node): State<Arc<Node>>, caller: Caller, body: Bytes) -> Response {
    let request: BatchRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => return refuse(&error),
    };
    let commands = request.commands.map_or_else(Vec::new, |list| list.0);
    if commands.iter().map(Command::channels).sum::<usize>() > MAX_CHANNELS {
        let reason = format!("the commands have more than {MAX_CHANNELS} channels");
        return (StatusCode::BAD_REQUEST, reason).into_response();
    }
    let at_once = match request.parallel {
        Some(true) => MAX_AT_ONCE,
        _ => 1,
    };
    let broadcasts = commands.iter().filter(|command| command.channels() > 0);
    let keyed = KeyedNode {
        node: &node,
        key: &caller.key,
        // The broadcasts that run at the same time share the limit.
        channels_at_once: MAX_AT_ONCE / broadcasts.count().clamp(1, at_once),
    };
    // What the answers take together. A short request can ask for the same large history many times.
    // An answer that exceeds the limit stays, because its call was made.
    let used_bytes = AtomicUsize::new(0);
    let max_bytes = node.config.limits.api_request_bytes.get();
    let calls = commands.into_iter().map(async |Command(command)| {
        let answer = match command {
            Some(_) if used_bytes.load(Relaxed) >= max_bytes => Err(ClientError::LIMIT_EXCEEDED),
            Some((method, call)) => keyed.call(method, method.name(), call).await,
            None => Err(ClientError::METHOD_NOT_FOUND),
        };
        match answer {
            Ok(answer) => {
                used_bytes.fetch_add(answer.get().len(), Relaxed);
                Reply::Answer(answer)
            }
            Err(error) => Reply::Error {
                error: error.into(),
            },
        }
    });
    let replies = run_calls(calls, at_once).await;
    Json(BatchResult { replies }).into_response()
}

/// Makes the calls, at most `at_once` of them at the same time. The results are in the order of the
/// calls.
async fn run_calls<C: Future>(
    mut calls: impl Iterator<Item = C>,
    at_once: usize,
) -> Vec<C::Output> {
    // `StreamExt::buffered` does the same, but the compiler then cannot see that `batch` is `Send`.
    let mut running: FuturesOrdered<_> = calls.by_ref().take(at_once).collect();
    let mut results = Vec::with_capacity(running.len() + calls.size_hint().0);
    while let Some(result) = running.next().await {
        results.push(result);
        running.extend(calls.next());
    }
    results
}
