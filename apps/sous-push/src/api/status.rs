//! User online status and sous-realtime webhook endpoints (Phase 4B).

use std::sync::Arc;

use axum::Router;

use super::Api;

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
}

/// Mounted outside API-key middleware because sous-realtime signs requests directly.
pub fn public_routes() -> Router<Arc<Api>> {
    Router::new()
}
