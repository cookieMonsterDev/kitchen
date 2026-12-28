//! The HTTP API. The API reference in sous-docs describes it for callers.

mod admission;
mod bucket_events;
mod error;
mod events;
mod health;
mod id;
mod jobs;
mod lists;
#[cfg(test)]
mod tests;
mod uploads;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware::from_fn_with_state,
    routing::{get, post},
};

use crate::{
    config::{ApiKey, UploadSettings},
    recipes::Recipes,
    storage::Buckets,
    store::Store,
    telemetry::Telemetry,
};
use admission::{Admission, admit, admit_sender};
use error::ApiError;

const MAX_BODY_BYTES: usize = 64 * 1024;

pub struct ApiConfig {
    pub api_keys: Vec<ApiKey>,
    pub uploads: UploadSettings,
    pub recipes: Arc<Recipes>,
    pub max_concurrent_requests: u32,
    /// That of the jobs.
    pub lease_duration: Duration,
    pub client: reqwest::Client,
    pub telemetry: Telemetry,
}

/// What the handlers share.
struct Api {
    store: Store,
    buckets: Arc<Buckets>,
    uploads: UploadSettings,
    recipes: Arc<Recipes>,
    lease_duration: Duration,
    admission: Admission,
    client: reqwest::Client,
}

pub fn router(store: Store, buckets: Arc<Buckets>, config: ApiConfig) -> Router {
    let api = Arc::new(Api {
        store: store.clone(),
        buckets,
        lease_duration: config.lease_duration,
        uploads: config.uploads,
        recipes: config.recipes,
        admission: Admission::new(config.api_keys, config.max_concurrent_requests),
        client: config.client,
    });
    let bucket_events = Router::new()
        .route("/v1/bucket-events/{alias}", post(bucket_events::receive))
        .route_layer(DefaultBodyLimit::max(bucket_events::MAX_BODY_BYTES))
        .route_layer(from_fn_with_state(Arc::clone(&api), admit_sender));
    let routes = Router::new()
        .route("/v1/uploads", get(uploads::list).post(uploads::create))
        .route("/v1/uploads/import", post(uploads::import))
        .route(
            "/v1/uploads/{id}",
            get(uploads::read).delete(uploads::delete),
        )
        .route("/v1/uploads/{id}/check", post(uploads::check))
        .route("/v1/uploads/{id}/download", post(uploads::download))
        .route("/v1/uploads/{id}/process", post(uploads::process))
        .route("/v1/jobs", get(jobs::list))
        .route("/v1/jobs/{id}/retry", post(jobs::retry))
        .route("/v1/events", get(events::list))
        .route("/v1/events/{id}/redeliver", post(events::redeliver))
        .route_layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        // Covers only the routes above: probes must work without a key and under load.
        .route_layer(from_fn_with_state(Arc::clone(&api), admit))
        .merge(bucket_events);
    let routes = config.telemetry.record_requests(routes).with_state(api);
    add_health(routes, store)
}

/// All that a node for processing answers.
pub fn health_router(store: Store) -> Router {
    add_health(Router::new(), store)
}

/// Adds the health probes, and the answers to requests that no route handles.
fn add_health(routes: Router, store: Store) -> Router {
    let health = Router::new()
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .with_state(store);
    routes
        .merge(health)
        .fallback(async || ApiError::not_found("no such path"))
        .method_not_allowed_fallback(async || ApiError::method_not_allowed())
}
