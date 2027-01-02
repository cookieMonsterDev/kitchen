//! Delivery and open tracking endpoint (`POST /v1/client/track`, Phase 4A).
//!
//! Mounted outside API-key and client-token middleware because each event carries a signed
//! tracking token from the notification payload.

use std::sync::Arc;

use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::post,
};
use jiff::Timestamp;
use serde::Deserialize;

use super::{
    Api, CLIENT_TRACK,
    admission::admit_signed,
    cors,
    error::ApiError,
    request::{List, Text, UnreadRequest},
};
use crate::{
    config::Feature,
    model::{AppName, millis, now},
    store::TrackingReport,
    tracking::{self, TrackingEventKind},
};

/// Maximum number of tracking events per request.
const MAX_EVENTS: usize = 100;

/// Maximum request body size for `POST /v1/client/track` (100 events fit well under 32 KiB).
const MAX_TRACK_BODY_BYTES: usize = 32 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackRequest<'a> {
    #[serde(borrow)]
    events: List<TrackEventRequest<'a>, MAX_EVENTS>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackEventRequest<'a> {
    #[serde(borrow)]
    token: Text<'a>,
    #[serde(borrow)]
    event: Text<'a>,
    #[serde(borrow)]
    at: Option<Text<'a>>,
}

/// Mounted outside client-token middleware because tracking tokens authenticate each event, while
/// still enforcing node admission slots, `BodyMemory`, and `REQUEST_TIMEOUT` via `admit_signed`.
pub fn public_routes(api: Arc<Api>) -> Router<Arc<Api>> {
    Router::new()
        .route(CLIENT_TRACK, post(record))
        .route_layer(from_fn_with_state(Arc::clone(&api), admit_signed))
        .route_layer(from_fn_with_state(api, allow_cors_on_error))
}

/// Adds CORS headers when `admit_signed` rejects a request before reaching `record`.
async fn allow_cors_on_error(
    State(api): State<Arc<Api>>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request.headers().get(header::ORIGIN).cloned();
    let mut response = next.run(request).await;
    if !response.headers().contains_key(header::VARY) {
        cors::allow(&api, origin.as_ref(), None, response.headers_mut());
    }
    response
}

async fn record(State(api): State<Arc<Api>>, request: UnreadRequest) -> Response {
    let origin = request.headers.get(header::ORIGIN).cloned();
    let mut matched_app: Option<AppName> = None;
    let outcome = handle(&api, request, &mut matched_app).await;
    let mut response = match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    };
    cors::allow(
        &api,
        origin.as_ref(),
        matched_app.as_ref(),
        response.headers_mut(),
    );
    response
}

async fn handle(
    api: &Api,
    request: UnreadRequest,
    matched_app: &mut Option<AppName>,
) -> Result<(), ApiError> {
    if !api.apps.values().any(|app| app.is_on(Feature::Tracking)) {
        return Err(ApiError::feature_off(
            "tracking",
            &AppName::from("<app>"),
            Feature::Tracking.setting(),
        ));
    }

    let body = request.read(MAX_TRACK_BODY_BYTES).await?;
    let parsed: TrackRequest<'_> = body.parse()?;

    if parsed.events.0.is_empty() || parsed.events.is_too_long() {
        return Err(ApiError::invalid_request(format!(
            "events must have 1 to {MAX_EVENTS} items"
        )));
    }

    let received_at = now();
    let oldest_allowed = received_at.saturating_sub(millis(api.retention));
    let mut reports = Vec::with_capacity(parsed.events.0.len());
    let mut single_app: Option<AppName> = None;
    let mut multiple_apps = false;

    for event in &parsed.events.0 {
        let kind: TrackingEventKind = event.event.parse().map_err(|_| {
            ApiError::must_be_one_of("event", TrackingEventKind::ALL.iter().map(|k| k.name()))
        })?;
        let at = match &event.at {
            Some(at_text) => at_text
                .parse::<Timestamp>()
                .map_err(|_| {
                    ApiError::invalid_request(
                        "at must be a time such as 2026-12-29T10:00:00Z".to_owned(),
                    )
                })?
                .as_millisecond()
                .clamp(oldest_allowed, received_at),
            None => received_at,
        };
        // Forged, malformed, foreign-app, and expired tokens are silently ignored so they never
        // block valid sibling events in the same batch or act as an unauthenticated oracle.
        let Ok(verified) = tracking::verify(&api.apps, &event.token, received_at, api.retention)
        else {
            continue;
        };
        match &single_app {
            None => single_app = Some(verified.app.clone()),
            Some(existing) if *existing != verified.app => multiple_apps = true,
            Some(_) => {}
        }
        reports.push(TrackingReport {
            app: verified.app,
            target: verified.target,
            kind,
            at,
        });
    }
    drop(body);

    if !multiple_apps {
        *matched_app = single_app;
    }

    if !reports.is_empty() {
        api.node
            .ask(api.node.store.record_tracking(reports))
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{body::Body, extract::Request, http::header};
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::{TestAnswer, TestApi},
        campaigns::{CampaignSchedule, parts_of},
        config::TrackingConfig,
        message::Content,
        model::{CampaignId, MessageId, Status, Urgency, millis, timestamp},
        store::{Audience, Finished, NewCampaign, Results},
        testing::{APP, ended, message, user},
    };

    const TRACK_KEY: &[u8] = b"api-test-tracking-secret-key-0123456789";

    async fn track(api: &TestApi, body: Value, origin: Option<&str>) -> TestAnswer {
        let mut req = Request::post(CLIENT_TRACK).header(header::CONTENT_TYPE, "application/json");
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        api.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }

    async fn api_with_tracking() -> TestApi {
        TestApi::with(|config| {
            let mut shop = crate::config::App::for_tests(APP);
            shop.tracking = Some(TrackingConfig::new(TRACK_KEY));
            config.apps.insert(APP.into(), shop.into());
        })
        .await
    }

    #[tokio::test]
    async fn returns_409_feature_off_and_unknown_when_tracking_is_disabled() {
        let api = TestApi::new().await;
        let answer = track(
            &api,
            json!({ "events": [{ "token": "abc", "event": "opened" }] }),
            Some("https://shop.example"),
        )
        .await;
        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "feature_off");
        assert!(answer.message().contains("tracking"), "{}", answer.body);
        assert_eq!(
            answer.headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://shop.example"
        );

        // GET /messages/{id}/deliveries reports `"tracking": "unknown"` when off.
        let msg = api.accept(message([user("ann")]), true).await;
        api.node
            .store
            .record_now(Results {
                finished: vec![Finished {
                    message: Arc::clone(&msg),
                    finished_at: now(),
                    deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
                }],
                ..Results::default()
            })
            .await
            .unwrap();
        let deliveries = api
            .call(
                "GET",
                &format!("/v1/apps/shop/messages/{}/deliveries", msg.id),
            )
            .await;
        assert_eq!(deliveries.status, StatusCode::OK);
        assert_eq!(deliveries.body["tracking"], "unknown");
        assert_eq!(
            deliveries.body["deliveries"][0]["delivered_at"],
            Value::Null
        );
        assert_eq!(deliveries.body["deliveries"][0]["opened_at"], Value::Null);
    }

    #[tokio::test]
    async fn records_valid_message_and_campaign_events_and_ignores_invalid_tokens() {
        let api = api_with_tracking().await;

        // 1. Direct message delivery.
        let msg = api.accept(message([user("ann")]), true).await;
        api.node
            .store
            .record_now(Results {
                finished: vec![Finished {
                    message: Arc::clone(&msg),
                    finished_at: msg.id.created_at() + 10,
                    deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
                }],
                ..Results::default()
            })
            .await
            .unwrap();

        let valid_token = tracking::sign_target(
            TRACK_KEY,
            tracking::Target::Message {
                id: msg.id,
                device_hash: tracking::device_hash("ann", "phone"),
            },
        );
        let foreign_token = tracking::sign_target(
            b"some-other-apps-secret-key-0123456789abc",
            tracking::Target::Message {
                id: msg.id,
                device_hash: tracking::device_hash("ann", "phone"),
            },
        );
        let old_token = tracking::sign_target(
            TRACK_KEY,
            tracking::Target::Message {
                id: MessageId::first_at(now() - millis(Duration::from_hours(24 * 60))),
                device_hash: tracking::device_hash("ann", "phone"),
            },
        );

        let t1 = now() - 2_000;
        let t2 = now() - 1_000;
        let answer = track(
            &api,
            json!({
                "events": [
                    { "token": "not-a-valid-token", "event": "delivered", "at": timestamp(t1).to_string() },
                    { "token": foreign_token.as_str(), "event": "opened", "at": timestamp(t1).to_string() },
                    { "token": old_token.as_str(), "event": "opened", "at": timestamp(t1).to_string() },
                    { "token": valid_token.as_str(), "event": "delivered", "at": timestamp(t1).to_string() },
                    { "token": valid_token.as_str(), "event": "opened", "at": timestamp(t2).to_string() },
                ]
            }),
            Some("https://shop.example"),
        )
        .await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        assert_eq!(
            answer.headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://shop.example"
        );

        let deliveries = api
            .call(
                "GET",
                &format!("/v1/apps/shop/messages/{}/deliveries", msg.id),
            )
            .await;
        assert_eq!(deliveries.status, StatusCode::OK);
        assert!(deliveries.body.get("tracking").is_none());
        assert_eq!(
            deliveries.body["deliveries"][0]["delivered_at"],
            timestamp(t1).to_string()
        );
        assert_eq!(
            deliveries.body["deliveries"][0]["opened_at"],
            timestamp(t2).to_string()
        );

        // 2. Campaign counts: null before reports, exact popcount after.
        let cmp_id = CampaignId::new();
        let start = now();
        let app = api.node.store.campaign(&APP.into(), cmp_id).await.unwrap();
        assert!(app.is_none());
        let app_cfg = crate::config::App::for_tests(APP);
        api.node
            .store
            .create_campaign(
                NewCampaign {
                    id: cmp_id,
                    app: APP.into(),
                    name: Some("Tracked".into()),
                    audience: Audience::Everyone,
                    content: Content::default(),
                    category: None,
                    urgency: Urgency::Normal,
                    options: None,
                    replace_id: None,
                    speed: None,
                    lifetime: 60_000,
                    parts: parts_of(
                        &CampaignSchedule {
                            send_at: None,
                            send_at_local: None,
                        },
                        &app_cfg,
                        start,
                    ),
                },
                None,
                start,
            )
            .await
            .unwrap();

        let before = api
            .call("GET", &format!("/v1/apps/shop/campaigns/{cmp_id}"))
            .await;
        assert_eq!(before.status, StatusCode::OK);
        assert_eq!(before.body["counts"]["delivered"], Value::Null);
        assert_eq!(before.body["counts"]["opened"], Value::Null);

        let cmp_tok_0 = tracking::sign_target(
            TRACK_KEY,
            tracking::Target::Campaign {
                id: cmp_id,
                part: 0,
                batch: 0,
                position: 0,
            },
        );
        let cmp_tok_1 = tracking::sign_target(
            TRACK_KEY,
            tracking::Target::Campaign {
                id: cmp_id,
                part: 0,
                batch: 0,
                position: 1,
            },
        );
        let res = track(
            &api,
            json!({
                "events": [
                    { "token": cmp_tok_0.as_str(), "event": "delivered" },
                    { "token": cmp_tok_1.as_str(), "event": "delivered" },
                    { "token": cmp_tok_1.as_str(), "event": "delivered" },
                    { "token": cmp_tok_0.as_str(), "event": "opened" },
                ]
            }),
            None,
        )
        .await;
        assert_eq!(res.status, StatusCode::NO_CONTENT);

        let after = api
            .call("GET", &format!("/v1/apps/shop/campaigns/{cmp_id}"))
            .await;
        assert_eq!(after.status, StatusCode::OK);
        assert_eq!(after.body["counts"]["delivered"], 2);
        assert_eq!(after.body["counts"]["opened"], 1);
    }

    #[tokio::test]
    async fn validates_track_request_schema_and_limits() {
        let api = api_with_tracking().await;

        // Empty list -> 422.
        assert_eq!(
            track(&api, json!({ "events": [] }), None).await.status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // 101 events -> 422.
        let too_many: Vec<_> = (0..101)
            .map(|_| json!({ "token": "x", "event": "opened" }))
            .collect();
        assert_eq!(
            track(&api, json!({ "events": too_many }), None)
                .await
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Unknown event type -> 422.
        assert_eq!(
            track(
                &api,
                json!({ "events": [{ "token": "x", "event": "clicked" }] }),
                None
            )
            .await
            .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Invalid `at` timestamp -> 422 without quoting value.
        let bad_at = track(
            &api,
            json!({ "events": [{ "token": "x", "event": "opened", "at": "hunter2" }] }),
            None,
        )
        .await;
        assert_eq!(bad_at.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!bad_at.message().contains("hunter2"));
        // Unknown field -> 422.
        assert_eq!(
            track(
                &api,
                json!({ "events": [{ "token": "x", "event": "opened", "extra": 1 }] }),
                None
            )
            .await
            .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Missing Content-Type -> 415.
        let no_ct = api
            .send(Request::post(CLIENT_TRACK).body(Body::from("{}")).unwrap())
            .await;
        assert_eq!(no_ct.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // Admission rejection (oversized > 4 MiB) still returns CORS headers.
        let huge = "x".repeat(crate::api::message_request::MAX_BODY_BYTES + 1);
        let rejected = api
            .send(
                Request::post(CLIENT_TRACK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ORIGIN, "https://shop.example")
                    .body(Body::from(huge))
                    .unwrap(),
            )
            .await;
        assert_eq!(rejected.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            rejected.headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://shop.example"
        );
    }

    #[tokio::test]
    async fn clamps_far_future_and_far_past_at_timestamps() {
        let api = api_with_tracking().await;
        let msg = api.accept(message([user("ann")]), true).await;
        api.node
            .store
            .record_now(Results {
                finished: vec![Finished {
                    message: Arc::clone(&msg),
                    finished_at: now(),
                    deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
                }],
                ..Results::default()
            })
            .await
            .unwrap();
        let token = tracking::sign_target(
            TRACK_KEY,
            tracking::Target::Message {
                id: msg.id,
                device_hash: tracking::device_hash("ann", "phone"),
            },
        );
        let before = now();
        let answer = track(
            &api,
            json!({
                "events": [
                    { "token": token.as_str(), "event": "delivered", "at": "1970-01-01T00:00:00Z" },
                    { "token": token.as_str(), "event": "opened", "at": "2099-01-01T00:00:00Z" },
                ]
            }),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let after = now();

        let deliveries = api
            .call(
                "GET",
                &format!("/v1/apps/shop/messages/{}/deliveries", msg.id),
            )
            .await;
        let delivered_at = deliveries.body["deliveries"][0]["delivered_at"]
            .as_str()
            .unwrap()
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let opened_at = deliveries.body["deliveries"][0]["opened_at"]
            .as_str()
            .unwrap()
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let retention = crate::config::Config::for_tests("/unused".as_ref()).retention;
        assert!(delivered_at >= before - millis(retention));
        assert!(opened_at >= before && opened_at <= after);
    }
}
