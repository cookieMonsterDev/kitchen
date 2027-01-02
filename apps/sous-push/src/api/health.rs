use axum::{extract::State, http::StatusCode};

use super::{Node, error::ApiError};

pub async fn live() -> StatusCode {
    StatusCode::OK
}

/// Ready while the node can read its database, store messages there and renew its lease.
pub async fn ready(State(node): State<Node>) -> Result<StatusCode, ApiError> {
    match node.problem().await {
        Some(problem) => Err(ApiError::unavailable(problem)),
        None => Ok(StatusCode::OK),
    }
}
