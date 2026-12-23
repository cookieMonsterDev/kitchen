use std::sync::Arc;

use axum::{extract::State, http::StatusCode};
use tracing::warn;

use super::{Api, error::ApiError};

pub async fn live() -> StatusCode {
    StatusCode::OK
}

/// Ready while the node can read its database.
pub async fn ready(State(api): State<Arc<Api>>) -> Result<StatusCode, ApiError> {
    api.store.ping().await.map_err(|error| {
        warn!(%error, "not ready");
        ApiError::unavailable("the database is unavailable")
    })?;
    Ok(StatusCode::OK)
}
