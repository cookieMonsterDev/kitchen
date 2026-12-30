//! UnifiedPush endpoint confirmation endpoint (Phase 5E).

use std::sync::Arc;

use axum::Router;

use super::Api;

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new()
}
