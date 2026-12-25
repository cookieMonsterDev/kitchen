//! The server API, with the paths, fields and codes of Centrifugo's HTTP API.

use std::{collections::BTreeSet, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::{
    config::SecretHash,
    node::Node,
    protocol::{Empty, ErrorReply},
};

#[derive(Clone)]
pub struct Api {
    pub router: Router,
    keys: Arc<BTreeSet<SecretHash>>,
}

/// Marks a request with a valid key.
#[derive(Clone)]
struct Authorized;

impl Api {
    pub fn new(node: Arc<Node>, keys: BTreeSet<SecretHash>) -> Self {
        let router = Router::new()
            .route("/api/publish", post(publish))
            .route_layer(from_fn(require_authorized))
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
        let is_authorized = key_of(request.headers()).is_some_and(|key| {
            let hash: SecretHash = Sha256::digest(key).into();
            self.keys.contains(&hash)
        });
        if is_authorized {
            request.extensions_mut().insert(Authorized);
        }
        is_authorized
    }
}

async fn require_authorized(request: Request<Body>, next: Next) -> Response {
    if request.extensions().get::<Authorized>().is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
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

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Result(Empty),
    Error(ErrorReply),
}

#[derive(Deserialize)]
struct PublishRequest<'a> {
    channel: String,
    #[serde(borrow)]
    data: &'a RawValue,
}

async fn publish(State(node): State<Arc<Node>>, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<PublishRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Err(error) = node.namespace(&request.channel) {
        return Json(Answer::Error(error.into())).into_response();
    }
    node.admit().await;
    // A part of the body would keep all of it in memory.
    let data = Bytes::copy_from_slice(request.data.get().as_bytes());
    node.publish(&request.channel, data, None);
    Json(Answer::Result(Empty {})).into_response()
}
