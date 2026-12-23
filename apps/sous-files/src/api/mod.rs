//! The HTTP API. `docs/api.md` describes it for callers.

mod admission;
mod error;
mod events;
mod health;
mod id;
#[cfg(test)]
mod tests;
mod uploads;

use std::sync::Arc;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware::from_fn_with_state,
    routing::{get, post},
};

use crate::{
    config::{ApiKey, UploadSettings},
    storage::Buckets,
    store::Store,
    telemetry::{Telemetry, record_request},
};
use admission::{Admission, admit};
use error::ApiError;

const MAX_BODY_BYTES: usize = 64 * 1024;

pub struct ApiConfig {
    pub api_keys: Vec<ApiKey>,
    pub uploads: UploadSettings,
    pub max_concurrent_requests: u32,
    pub telemetry: Telemetry,
}

/// What the handlers share.
struct Api {
    store: Store,
    buckets: Arc<Buckets>,
    uploads: UploadSettings,
    admission: Admission,
}

pub fn router(store: Store, buckets: Arc<Buckets>, config: ApiConfig) -> Router {
    let api = Arc::new(Api {
        store,
        buckets,
        uploads: config.uploads,
        admission: Admission::new(config.api_keys, config.max_concurrent_requests),
    });
    Router::new()
        .route("/v1/uploads", post(uploads::create))
        .route("/v1/uploads/{id}", get(uploads::read))
        .route("/v1/uploads/{id}/check", post(uploads::check))
        .route("/v1/events/{id}/redeliver", post(events::redeliver))
        .route_layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        // Covers only the routes above: probes must work without a key and under load.
        .route_layer(from_fn_with_state(Arc::clone(&api), admit))
        .route_layer(from_fn_with_state(config.telemetry, record_request))
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .fallback(async || ApiError::not_found("no such path"))
        .method_not_allowed_fallback(async || ApiError::method_not_allowed())
        .with_state(api)
}
