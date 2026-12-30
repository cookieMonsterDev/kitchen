//! Device batch import endpoint (Phase 2E).

use std::sync::Arc;

use axum::Router;

use super::Api;

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
}
