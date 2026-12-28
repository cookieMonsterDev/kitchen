use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};

use super::{
    Api,
    error::ApiError,
    id::Id,
    lists::{cursor, page_request},
    uploads::check_name,
};
use crate::{
    config::ApiKey,
    model::{Event, EventStatus, EventType, Listed},
    store::EventFilter,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    status: Option<EventStatus>,
    #[serde(rename = "type")]
    kind: Option<EventType>,
    upload_id: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Serialize)]
pub struct EventList {
    events: Vec<Listed<Event>>,
    next_cursor: Option<String>,
}

pub async fn list(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    request: Result<Query<ListRequest>, QueryRejection>,
) -> Result<Json<EventList>, ApiError> {
    let Query(request) = request?;
    let page = page_request("evt", request.limit, request.cursor.as_deref())?;
    check_name("upload_id", request.upload_id.as_deref())?;
    let filter = EventFilter {
        status: request.status,
        kind: request.kind,
        upload_id: request.upload_id,
    };
    let _slot = api.admission.take_list_slot(&api_key)?;
    let page = api.store.list_events(&api_key.id, filter, page).await?;
    Ok(Json(EventList {
        events: page.items,
        next_cursor: page.next.as_deref().map(cursor),
    }))
}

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
