//! Delivery and open tracking endpoint (Phase 4A).

use std::sync::Arc;

use axum::Router;

use super::Api;

/// Mounted outside client-token middleware because tracking tokens authenticate each event.
pub fn public_routes() -> Router<Arc<Api>> {
    Router::new()
}
