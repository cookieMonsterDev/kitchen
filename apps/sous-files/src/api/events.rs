use std::sync::Arc;

use axum::{Extension, Json, extract::State, http::StatusCode};

use super::{Api, error::ApiError, id::Id};
use crate::{config::ApiKey, model::Event};

pub async fn redeliver(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    Id(id): Id,
) -> Result<(StatusCode, Json<Event>), ApiError> {
    let event = api
        .store
        .redeliver(&api_key.id, &id)
        .await?
        .ok_or_else(|| ApiError::not_found("no such event"))?;
    Ok((StatusCode::ACCEPTED, Json(event)))
}
