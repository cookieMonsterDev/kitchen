//! Direct WebSocket connection endpoint (Phase 5D).

use std::sync::Arc;

use axum::Router;

use super::Api;

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new()
}
