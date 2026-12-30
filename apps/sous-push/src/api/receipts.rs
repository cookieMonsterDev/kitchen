//! Huawei delivery receipts endpoint (Phase 5B).

use std::sync::Arc;

use axum::Router;

use super::Api;

/// Mounted outside API-key middleware because Huawei signs requests directly.
pub fn public_routes() -> Router<Arc<Api>> {
    Router::new()
}
