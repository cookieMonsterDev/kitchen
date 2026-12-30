//! Read and clear-everywhere endpoints (Phase 4C).

use std::sync::Arc;

use axum::Router;

use super::Api;

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
}

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new()
}
