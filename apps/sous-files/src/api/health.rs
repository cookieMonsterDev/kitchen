use axum::{extract::State, http::StatusCode};
use tracing::warn;

use super::error::ApiError;
use crate::store::Store;

pub async fn live() -> StatusCode {
    StatusCode::OK
}

/// Ready while the node can read its database.
pub async fn ready(State(store): State<Store>) -> Result<StatusCode, ApiError> {
    store.ping().await.map_err(|error| {
        warn!(%error, "not ready");
        ApiError::unavailable("the database is unavailable")
    })?;
    Ok(StatusCode::OK)
}
