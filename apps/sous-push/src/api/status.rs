//! Whether users are online: reports of the app, and the signed events of sous-realtime.

use std::{collections::BTreeMap, sync::Arc};

use aws_lc_rs::constant_time::verify_slices_are_equal;
use axum::{
    Extension, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware::from_fn_with_state,
    routing::{post, put},
};
use jiff::Timestamp;
use kitchen_webhooks::SigningKeys;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Api,
    admission::{Caller, admit_signed},
    error::ApiError,
    id::Names,
    message_request::MAX_ID_BYTES,
    request::{List, Text, UnreadRequest, check_name},
};
use crate::{
    config::{App, Feature, Permission},
    model::{Millis, millis, now},
    store::{STATUS_LIFE, UserStatus},
};

const MAX_BODY_BYTES: usize = 1024;

/// Plenty for the 100 events that sous-realtime sends at most at once.
const MAX_EVENTS_BODY_BYTES: usize = 256 * 1024;

/// Upper bound on events deserialized from one status batch (sous-realtime sends at most 100).
const MAX_EVENTS: usize = 500;

/// How much the clocks of the two servers may differ, with the way of the request.
const MAX_AGE_SECONDS: u64 = 5 * 60;

pub fn routes() -> Router<Arc<Api>> {
    Router::new().route("/users/{user}/status", put(report))
}

/// Outside of the check of API keys, because sous-realtime signs its requests instead.
pub fn public_routes(api: Arc<Api>) -> Router<Arc<Api>> {
    Router::new()
        .route("/v1/apps/{app}/user-status-events", post(receive))
        .route_layer(from_fn_with_state(api, admit_signed))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusRequest {
    online: bool,
}

async fn report(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<StatusCode, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    let app = api.app(&app)?;
    let Some(config) = &app.only_when_needed else {
        return Err(feature_off(app, Feature::OnlyWhenNeeded.setting()));
    };
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let StatusRequest { online } = body.parse()?;
    drop(body);
    let at = now();
    let status = UserStatus {
        is_online: online,
        at,
        holds_until: at + millis(config.online_for),
    };
    let users = BTreeMap::from([(&*user, status)]);
    api.node
        .ask(api.node.store.report_status(&app.name, &users))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn feature_off(app: &App, setting: &str) -> ApiError {
    ApiError::feature_off("the status of users", &app.name, setting)
}

#[derive(Deserialize)]
struct Batch<'a> {
    #[serde(borrow)]
    data: BatchData<'a>,
}

#[derive(Deserialize)]
struct BatchData<'a> {
    #[serde(borrow)]
    events: List<&'a RawValue, MAX_EVENTS>,
}

#[derive(Deserialize)]
struct Event<'a> {
    #[serde(borrow, rename = "type")]
    kind: Text<'a>,
    #[serde(borrow)]
    timestamp: Text<'a>,
    #[serde(borrow)]
    data: EventData<'a>,
}

#[derive(Deserialize)]
struct EventData<'a> {
    #[serde(borrow)]
    id: Text<'a>,
}

/// sous-realtime sends events again until it gets a success. So one that means nothing here is ignored
/// instead of refused, because it would keep all later ones waiting.
async fn receive(
    State(api): State<Arc<Api>>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<StatusCode, ApiError> {
    // Whoever asks is not known yet, and learns nothing about apps or configured features.
    let app = api.apps.get(&*app).ok_or_else(wrong_signature)?;
    let keys = app
        .only_when_needed
        .as_ref()
        .and_then(|config| config.realtime_secrets.as_ref())
        .ok_or_else(wrong_signature)?;
    let at = now();
    let (id, timestamp, signatures) =
        parse_signature_headers(&request.headers, at).ok_or_else(wrong_signature)?;
    let body = request.read(MAX_EVENTS_BODY_BYTES).await?;
    if !verify_signature(keys, &id, timestamp, &signatures, &body) {
        return Err(wrong_signature());
    }
    let batch: Batch<'_> = body.parse()?;
    if batch.data.events.is_too_long() {
        return Err(ApiError::invalid_request(format!(
            "events can have at most {MAX_EVENTS} entries"
        )));
    }
    let users = statuses(&batch.data.events.0, at);
    drop(body);
    let users = users.iter().map(|(user, status)| (&**user, *status));
    api.node
        .ask(api.node.store.report_status(&app.name, &users.collect()))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn wrong_signature() -> ApiError {
    ApiError::unauthorized("the request has no valid signature of the last five minutes")
}

/// Validates presence and freshness of Standard Webhooks headers before reading the request body.
fn parse_signature_headers(headers: &HeaderMap, now: Millis) -> Option<(Box<str>, i64, Box<str>)> {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let timestamp: i64 = header("webhook-timestamp")?.parse().ok()?;
    if timestamp.abs_diff(now / 1000) > MAX_AGE_SECONDS {
        return None;
    }
    Some((
        header("webhook-id")?.into(),
        timestamp,
        header("webhook-signature")?.into(),
    ))
}

/// Checks the Standard Webhooks signature against any configured key, so keys can rotate.
fn verify_signature(
    keys: &SigningKeys,
    id: &str,
    timestamp: i64,
    signatures: &str,
    body: &[u8],
) -> bool {
    let ours = keys.sign(id, timestamp, body);
    signatures.split(' ').any(|theirs| {
        let is_equal =
            |our: &str| verify_slices_are_equal(our.as_bytes(), theirs.as_bytes()).is_ok();
        ours.split(' ').any(is_equal)
    })
}

/// The last status of each user, by the times of the events.
fn statuses(events: &[&RawValue], now: Millis) -> BTreeMap<Box<str>, UserStatus> {
    let mut users: BTreeMap<Box<str>, UserStatus> = BTreeMap::new();
    for event in events {
        let Ok(event) = serde_json::from_str::<Event<'_>>(event.get()) else {
            continue;
        };
        let is_online = match &*event.kind {
            "user.online" => true,
            "user.offline" => false,
            _ => continue,
        };
        let user = event.data.id;
        let Ok(at) = event.timestamp.parse::<Timestamp>() else {
            continue;
        };
        if check_name("id", &user, MAX_ID_BYTES).is_err() {
            continue;
        }
        let at = at.as_millisecond();
        let status = UserStatus {
            is_online,
            at,
            // sous-realtime only tells changes, so this holds until the next one.
            holds_until: at + millis(STATUS_LIFE),
        };
        let last = users.entry(user.into()).or_insert(status);
        if last.at <= at {
            *last = status;
        }
    }
    // A clock that is ahead must not make later reports look old.
    for status in users.values_mut().filter(|status| status.at > now) {
        status.at = now;
        status.holds_until = now + millis(STATUS_LIFE);
    }
    users
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{body::Body, extract::Request, http::header};
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::{TestAnswer, TestApi},
        config::OnlyWhenNeededConfig,
        model::timestamp,
        store::UserRow,
        testing::APP,
    };

    const PATH: &str = "/v1/apps/shop/users/ann/status";
    const EVENTS: &str = "/v1/apps/shop/user-status-events";
    const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
    const OLD_SECRET: &str = "whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD";
    const OTHER_SECRET: &str = "whsec_plJ3nmyCDGBKInavdOK15jsl0hVXkBGn";

    async fn api_with(secrets: Option<&str>) -> TestApi {
        let secrets = secrets.map(|secrets| SigningKeys::parse(secrets).unwrap());
        TestApi::with(|config| {
            let mut shop = App::for_tests(APP);
            shop.only_when_needed = Some(OnlyWhenNeededConfig {
                wait: Duration::from_secs(10),
                online_for: Duration::from_secs(120),
                realtime_secrets: secrets,
            });
            config.apps.insert(APP.into(), shop.into());
        })
        .await
    }

    fn event(kind: &str, user: &str, at: Millis) -> Value {
        json!({ "type": kind, "timestamp": timestamp(at), "data": { "id": user } })
    }

    /// A request as sous-realtime makes it.
    async fn send(api: &TestApi, secret: &str, sent_at: Millis, events: Value) -> TestAnswer {
        let body = json!({
            "type": "batch",
            "timestamp": timestamp(sent_at),
            "data": { "events": events },
        });
        let body = body.to_string();
        let seconds = sent_at / 1000;
        let keys = SigningKeys::parse(secret).unwrap();
        let signature = keys.sign("msg_1", seconds, body.as_bytes());
        let request = Request::post(EVENTS)
            .header(header::CONTENT_TYPE, "application/json")
            .header("webhook-id", "msg_1")
            .header("webhook-timestamp", seconds)
            .header("webhook-signature", signature);
        api.send(request.body(Body::from(body)).unwrap()).await
    }

    async fn status_of(api: &TestApi, user: &str) -> Option<UserRow> {
        api.node.store.user(&APP.into(), user).await.unwrap()
    }

    #[tokio::test]
    async fn a_report_of_the_app_holds_for_a_while() {
        let api = api_with(None).await;
        for online in [true, false] {
            let before = now();
            let answer = api
                .send_json("PUT", PATH, json!({ "online": online }))
                .await;
            assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
            let row = status_of(&api, "ann").await.unwrap();
            assert_eq!(row.online, Some(online));
            assert!(row.status_at.unwrap() >= before);
            assert_eq!(row.online_until, row.status_at.map(|at| at + 120_000));
        }
        for wrong in [
            json!({}),
            json!({ "online": 1 }),
            json!({ "online": true, "at": 1 }),
        ] {
            let answer = api.send_json("PUT", PATH, wrong).await;
            assert_eq!(answer.code(), "invalid_request");
        }
        let long = format!("/v1/apps/shop/users/{}/status", "x".repeat(256));
        let answer = api.send_json("PUT", &long, json!({ "online": true })).await;
        assert_eq!(answer.code(), "invalid_request");
    }

    #[tokio::test]
    async fn is_refused_while_the_feature_is_off() {
        let api = TestApi::new().await;
        let answer = api.send_json("PUT", PATH, json!({ "online": true })).await;
        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "feature_off");
        assert!(answer.message().contains("apps.shop.only_when_needed`"));
        for api in [api, api_with(None).await] {
            let answer = send(&api, SECRET, now(), json!([])).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
            assert_eq!(answer.code(), "unauthorized");
        }
    }

    #[tokio::test]
    async fn events_hold_until_the_next_one_whichever_comes_last() {
        let api = api_with(Some(SECRET)).await;
        let at = now() - 60_000;
        // One batch can have both, in any order.
        let events = json!([
            event("user.offline", "bob", at + 1),
            event("user.online", "bob", at),
            event("user.online", "ann", at),
        ]);
        let answer = send(&api, SECRET, now(), events).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
        let ann = status_of(&api, "ann").await.unwrap();
        assert_eq!((ann.online, ann.status_at), (Some(true), Some(at)));
        assert_eq!(ann.online_until, Some(at + millis(STATUS_LIFE)));
        assert_eq!(status_of(&api, "bob").await.unwrap().online, Some(false));

        // An older one that comes late, as after a failed request, is a success and changes nothing.
        let late = json!([event("user.offline", "ann", at - 1)]);
        let answer = send(&api, SECRET, now(), late).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        assert_eq!(status_of(&api, "ann").await.unwrap(), ann);
    }

    #[tokio::test]
    async fn an_event_that_means_nothing_does_not_stop_the_others() {
        let api = api_with(Some(SECRET)).await;
        let at = now();
        let events = json!([
            { "type": "channel.occupied", "timestamp": timestamp(at), "data": { "channel": "a" } },
            { "type": "user.online", "timestamp": "yesterday", "data": { "id": "zoe" } },
            event("user.online", "", at),
            event("user.online", &"x".repeat(256), at),
            event("user.online", "nul\0", at),
            7,
            event("user.online", "ann", at),
        ]);
        let answer = send(&api, SECRET, at, events).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.body);
        assert_eq!(status_of(&api, "ann").await.unwrap().online, Some(true));
        assert_eq!(status_of(&api, "zoe").await, None);
    }

    #[tokio::test]
    async fn a_clock_that_is_ahead_does_not_block_later_reports() {
        let api = api_with(Some(SECRET)).await;
        let events = json!([event("user.online", "ann", now() + 200_000)]);
        send(&api, SECRET, now(), events).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        api.send_json("PUT", PATH, json!({ "online": false })).await;
        assert_eq!(status_of(&api, "ann").await.unwrap().online, Some(false));
    }

    #[tokio::test]
    async fn a_wrong_or_old_signature_changes_nothing() {
        let api = api_with(Some(&format!("{SECRET} {OLD_SECRET}"))).await;
        let events = || json!([event("user.online", "ann", now())]);
        for (secret, sent_at) in [
            (OTHER_SECRET, now()),
            (SECRET, now() - 302_000),
            (SECRET, now() + 302_000),
        ] {
            let answer = send(&api, secret, sent_at, events()).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
            assert_eq!(answer.code(), "unauthorized");
        }
        // Not signed at all (even non-JSON -> 401 before body read, not 415), or for another app.
        for path in [EVENTS, "/v1/apps/unknown/user-status-events"] {
            let request = Request::post(path).header(header::CONTENT_TYPE, "text/plain");
            let answer = api.send(request.body(Body::from("{}")).unwrap()).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
        }
        assert_eq!(status_of(&api, "ann").await, None);
        // Either key fits, and sous-realtime can sign with several too.
        for secret in [OLD_SECRET, &format!("{OTHER_SECRET} {SECRET}")] {
            let answer = send(&api, secret, now(), events()).await;
            assert_eq!(answer.status, StatusCode::NO_CONTENT);
        }
    }
}
