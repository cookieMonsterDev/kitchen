use axum::{extract::State, http::StatusCode};
use tracing::warn;

use crate::store::Store;

pub async fn live() -> StatusCode {
    StatusCode::OK
}

/// Ready while the node reaches its database.
pub async fn ready(State(store): State<Store>) -> StatusCode {
    match store.ping().await {
        Ok(()) => StatusCode::OK,
        Err(error) => {
            warn!(%error, "the database is unreachable");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
