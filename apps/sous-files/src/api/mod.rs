mod health;

use axum::{Router, routing::get};

use crate::store::Store;

pub fn router(store: Store) -> Router {
    Router::new()
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .with_state(store)
}
