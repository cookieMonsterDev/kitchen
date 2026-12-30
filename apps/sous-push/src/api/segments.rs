//! Segments and audience preview endpoints (Phase 2A).

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    Api,
    admission::Caller,
    error::ApiError,
    id::Names,
    request::{Text, UnreadRequest, check_name},
    topics::MAX_TOPIC_BYTES,
};
use crate::{
    audience::Filter,
    config::Permission,
    model::{ProviderKind, timestamp},
    store::{Audience, AudiencePreview, SegmentRecord},
};

/// Maximum segment name length in bytes.
pub const MAX_SEGMENT_NAME_BYTES: usize = 64;

/// Maximum JSON body size for segment definitions and audience previews.
const MAX_BODY_BYTES: usize = 32 * 1024;

const UNKNOWN_SEGMENT: &str = "there is no such segment";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SegmentRequest<'a> {
    #[serde(borrow)]
    filter: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AudienceRequest<'a> {
    #[serde(borrow)]
    Word(Text<'a>),
    #[serde(borrow)]
    Object(AudienceObject<'a>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudienceObject<'a> {
    #[serde(borrow)]
    topic: Option<Text<'a>>,
    #[serde(borrow)]
    segment: Option<Text<'a>>,
    #[serde(borrow)]
    filter: Option<&'a RawValue>,
}

#[derive(Serialize)]
struct SegmentView<'a> {
    name: &'a str,
    filter: &'a Filter,
    updated_at: Timestamp,
}

impl<'a> From<&'a SegmentRecord> for SegmentView<'a> {
    fn from(record: &'a SegmentRecord) -> Self {
        Self {
            name: &record.name,
            filter: &record.filter,
            updated_at: timestamp(record.updated_at),
        }
    }
}

#[derive(Serialize)]
struct SegmentListView<'a> {
    segments: Vec<SegmentView<'a>>,
}

#[derive(Serialize)]
struct AudiencePreviewView {
    devices: u64,
    users: u64,
    by_provider: BTreeMap<ProviderKind, u64>,
    is_complete: bool,
}

impl From<AudiencePreview> for AudiencePreviewView {
    fn from(preview: AudiencePreview) -> Self {
        Self {
            devices: preview.devices,
            users: preview.users,
            by_provider: preview.by_provider,
            is_complete: preview.is_complete,
        }
    }
}

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/segments", get(list))
        .route("/segments/{name}", get(read).put(put).delete(delete))
        .route("/audiences/preview", post(preview))
}

async fn list(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentRead)?;
    let app = &api.app(&app)?.name;
    let records = api.node.ask(api.node.store.segments(app)).await?;
    let view = SegmentListView {
        segments: records.iter().map(SegmentView::from).collect(),
    };
    Ok(Json(view).into_response())
}

async fn read(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentRead)?;
    let app = &api.app(&app)?.name;
    check_name("segment", &name, MAX_SEGMENT_NAME_BYTES)?;
    let record = api.node.ask(api.node.store.segment(app, &name)).await?;
    let record = record.ok_or_else(|| ApiError::not_found(UNKNOWN_SEGMENT))?;
    Ok(Json(SegmentView::from(&record)).into_response())
}

async fn put(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentWrite)?;
    let app = &api.app(&app)?.name;
    check_name("segment", &name, MAX_SEGMENT_NAME_BYTES)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let parsed: SegmentRequest = body.parse()?;
    let filter = Filter::from_json(parsed.filter.get())
        .map_err(|error| ApiError::invalid_request(error.to_string()))?;
    drop(body);
    let saved = api
        .node
        .ask(api.node.store.put_segment(app, &name, &filter))
        .await?;
    Ok(Json(SegmentView::from(&saved)).into_response())
}

async fn delete(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
) -> Result<StatusCode, ApiError> {
    caller.require(&app, Permission::ContentWrite)?;
    let app = &api.app(&app)?.name;
    check_name("segment", &name, MAX_SEGMENT_NAME_BYTES)?;
    let removed = api
        .node
        .ask(api.node.store.delete_segment(app, &name))
        .await?;
    if !removed {
        return Err(ApiError::not_found(UNKNOWN_SEGMENT));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn preview(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentRead)?;
    let app = &api.app(&app)?.name;
    let body = request.read(MAX_BODY_BYTES).await?;
    let input: AudienceRequest = body.parse().map_err(|_| {
        ApiError::invalid_request(
            "audience must be \"everyone\", or an object with one of `topic`, `segment` and `filter`",
        )
    })?;
    let audience = match input {
        AudienceRequest::Word(word) if &*word == "everyone" => Audience::Everyone,
        AudienceRequest::Word(_) => {
            return Err(ApiError::invalid_request(
                "audience must be \"everyone\", or an object with one of `topic`, `segment` and `filter`",
            ));
        }
        AudienceRequest::Object(obj) => match (obj.topic, obj.segment, obj.filter) {
            (Some(topic), None, None) => {
                check_name("topic", &topic, MAX_TOPIC_BYTES)?;
                Audience::Topic(topic.into())
            }
            (None, Some(segment), None) => {
                check_name("segment", &segment, MAX_SEGMENT_NAME_BYTES)?;
                let found = api.node.ask(api.node.store.segment(app, &segment)).await?;
                let record = found.ok_or_else(|| ApiError::not_found(UNKNOWN_SEGMENT))?;
                Audience::Filter(Box::new(record.filter))
            }
            (None, None, Some(raw)) => {
                let filter = Filter::from_json(raw.get())
                    .map_err(|error| ApiError::invalid_request(error.to_string()))?;
                Audience::Filter(Box::new(filter))
            }
            _ => {
                return Err(ApiError::invalid_request(
                    "audience must have exactly one of `topic`, `segment` and `filter`",
                ));
            }
        },
    };
    drop(body);
    let counts = api
        .node
        .ask(api.node.store.preview_audience(app, &audience))
        .await?;
    Ok(Json(AudiencePreviewView::from(counts)).into_response())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::testing::TestApi;

    #[tokio::test]
    async fn manages_segments_and_previews_audiences() {
        let api = TestApi::new().await;
        // Register two devices across two users.
        assert_eq!(
            api.send_json(
                "PUT",
                "/v1/apps/shop/users/ann/devices/phone",
                json!({
                    "platform": "ios",
                    "address": { "apns": { "token": "aa11", "environment": "production" } },
                    "language": "de-CH",
                    "app_version": "3.2.1",
                    "attributes": { "plan": "pro" },
                }),
            )
            .await
            .status,
            StatusCode::CREATED
        );
        assert_eq!(
            api.send_json(
                "PUT",
                "/v1/apps/shop/users/bob/devices/phone",
                json!({
                    "platform": "android",
                    "address": { "fcm": { "token": "fcm-b1" } },
                    "language": "en-US",
                    "app_version": "2.0.0",
                }),
            )
            .await
            .status,
            StatusCode::CREATED
        );

        let put = api
            .send_json(
                "PUT",
                "/v1/apps/shop/segments/pro-ios",
                json!({
                    "filter": {
                        "all": [
                            { "platform": ["ios"] },
                            { "attribute": "plan", "is": "pro" }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(put.status, StatusCode::OK);
        assert_eq!(put.body["name"], "pro-ios");

        let listed = api.call("GET", "/v1/apps/shop/segments").await;
        assert_eq!(listed.status, StatusCode::OK);
        assert_eq!(listed.body["segments"].as_array().unwrap().len(), 1);

        let fetched = api.call("GET", "/v1/apps/shop/segments/pro-ios").await;
        assert_eq!(fetched.status, StatusCode::OK);
        assert_eq!(fetched.body["name"], "pro-ios");

        // Preview everyone.
        let everyone = api
            .send_json("POST", "/v1/apps/shop/audiences/preview", json!("everyone"))
            .await;
        assert_eq!(everyone.status, StatusCode::OK);
        assert_eq!(
            everyone.body,
            json!({
                "devices": 2,
                "users": 2,
                "by_provider": { "apns": 1, "fcm": 1 },
                "is_complete": true,
            })
        );

        // Preview named segment.
        let seg = api
            .send_json(
                "POST",
                "/v1/apps/shop/audiences/preview",
                json!({ "segment": "pro-ios" }),
            )
            .await;
        assert_eq!(seg.status, StatusCode::OK);
        assert_eq!(
            seg.body,
            json!({
                "devices": 1,
                "users": 1,
                "by_provider": { "apns": 1 },
                "is_complete": true,
            })
        );

        // Preview inline filter.
        let inline = api
            .send_json(
                "POST",
                "/v1/apps/shop/audiences/preview",
                json!({ "filter": { "language": "en" } }),
            )
            .await;
        assert_eq!(inline.status, StatusCode::OK);
        assert_eq!(inline.body["devices"], 1);
        assert_eq!(inline.body["by_provider"], json!({ "fcm": 1 }));

        // Preview topic.
        assert_eq!(
            api.call("PUT", "/v1/apps/shop/users/ann/topics/news")
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        let topic = api
            .send_json(
                "POST",
                "/v1/apps/shop/audiences/preview",
                json!({ "topic": "news" }),
            )
            .await;
        assert_eq!(topic.status, StatusCode::OK);
        assert_eq!(topic.body["devices"], 1);

        // Missing segment -> 404.
        assert_eq!(
            api.send_json(
                "POST",
                "/v1/apps/shop/audiences/preview",
                json!({ "segment": "missing" }),
            )
            .await
            .status,
            StatusCode::NOT_FOUND
        );

        // Delete segment.
        assert_eq!(
            api.call("DELETE", "/v1/apps/shop/segments/pro-ios")
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            api.call("DELETE", "/v1/apps/shop/segments/pro-ios")
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn enforces_segment_permissions_and_rejects_bad_filters() {
        let read_only = TestApi::with_permissions([Permission::ContentRead]).await;
        assert_eq!(
            read_only
                .send_json(
                    "PUT",
                    "/v1/apps/shop/segments/ios",
                    json!({ "filter": { "platform": ["ios"] } }),
                )
                .await
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            read_only.call("GET", "/v1/apps/shop/segments").await.status,
            StatusCode::OK
        );

        let api = TestApi::new().await;
        let bad = api
            .send_json(
                "PUT",
                "/v1/apps/shop/segments/bad",
                json!({ "filter": { "platform": ["invalid-os"] } }),
            )
            .await;
        assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!bad.message().contains("invalid-os"));
    }
}
