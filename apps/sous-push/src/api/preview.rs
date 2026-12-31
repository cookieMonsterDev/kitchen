//! What a message would do, without sending it.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use axum::{
    Extension, Json,
    extract::State,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::Value;

use super::{
    Api,
    admission::Caller,
    error::ApiError,
    id::Names,
    message_request::{MAX_BODY_BYTES, SendContext, message_template_names, read_message},
    request::UnreadRequest,
};
use crate::{
    config::Permission,
    decision::{End, Verdict},
    dispatch::{Assumption, Preview, PreviewCounts, PreviewDevice, PreviewPayload},
    model::{ProviderKind, timestamp},
    reason::{Explanation, Reason},
};

/// The devices that an answer names. The counts have all.
pub(super) const MAX_DEVICES: usize = 100;

#[derive(Serialize)]
pub(super) struct PreviewView<'a> {
    devices: Vec<DeviceView<'a>>,
    more: u32,
    counts: CountsView,
    payloads: Vec<PayloadView<'a>>,
    assumptions: Vec<AssumptionView>,
}

#[derive(Serialize)]
struct DeviceView<'a> {
    user: &'a str,
    device: Option<&'a str>,
    provider: Option<ProviderKind>,
    verdict: &'static str,
    /// `now`, or the time until which it waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Explanation<'static>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<usize>,
}

#[derive(Serialize)]
pub struct CountsView {
    send: u32,
    wait: u32,
    fail: u32,
    expire: u32,
    #[serde(skip_serializing_if = "is_zero")]
    skip: u32,
    #[serde(skip_serializing_if = "is_zero")]
    replace: u32,
    reasons: BTreeMap<&'static str, u32>,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

impl From<&PreviewCounts> for CountsView {
    fn from(counts: &PreviewCounts) -> Self {
        let reasons = counts.reasons.iter();
        Self {
            send: counts.send,
            wait: counts.wait,
            fail: counts.fail,
            expire: counts.expire,
            skip: counts.skip,
            replace: counts.replace,
            reasons: reasons
                .map(|(reason, count)| (reason.code(), *count))
                .collect(),
        }
    }
}

#[derive(Serialize)]
pub struct PayloadView<'a> {
    provider: ProviderKind,
    size: usize,
    limit: usize,
    headers: BTreeMap<&'a str, String>,
    body: &'a Value,
}

impl<'a> From<&'a PreviewPayload> for PayloadView<'a> {
    fn from(payload: &'a PreviewPayload) -> Self {
        let headers = payload.headers.iter().map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes());
            (name.as_str(), value.into_owned())
        });
        Self {
            provider: payload.provider,
            size: payload.size,
            limit: payload.limit,
            headers: headers.collect(),
            body: &payload.body,
        }
    }
}

#[derive(Serialize)]
pub struct AssumptionView {
    code: &'static str,
    sentence: &'static str,
}

impl From<&Assumption> for AssumptionView {
    fn from(assumption: &Assumption) -> Self {
        Self {
            code: assumption.code(),
            sentence: assumption.sentence(),
        }
    }
}

/// Takes the body of `POST /messages`.
pub async fn preview(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = api.app(&app)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let names = message_template_names(&body, app)?;
    let loaded = if names.is_empty() {
        HashMap::new()
    } else {
        let refs: Vec<&str> = names.iter().map(Box::as_ref).collect();
        api.node
            .ask(api.node.store.templates_by_name(&app.name, &refs))
            .await?
    };
    let context = SendContext {
        app,
        providers: &api.node.providers,
        templates: &loaded,
        trace: None,
    };
    let messages = read_message(&body, &context)?;
    drop(body);
    let [message] = <[_; 1]>::try_from(messages).expect("the body has one message");
    let preview = api.node.preview(&message, MAX_DEVICES).await?;
    Ok(Json(view(&preview)).into_response())
}

pub(super) fn view(preview: &Preview) -> PreviewView<'_> {
    PreviewView {
        devices: preview.devices.iter().map(device).collect(),
        more: preview.more,
        counts: (&preview.counts).into(),
        payloads: preview.payloads.iter().map(Into::into).collect(),
        assumptions: preview.assumptions.iter().map(Into::into).collect(),
    }
}

fn device(device: &PreviewDevice) -> DeviceView<'_> {
    let (verdict, at, reason) = match device.verdict {
        Verdict::Send => ("send", Some("now".to_owned()), None),
        Verdict::Wait { until, reason } => {
            ("wait", Some(timestamp(until).to_string()), Some(reason))
        }
        Verdict::End { end, reason } => (word(end), None, Some(reason)),
    };
    DeviceView {
        user: &device.user,
        device: device.device.as_deref(),
        provider: device.provider,
        verdict,
        at,
        reason: reason.map(Reason::explain),
        payload: device.payload,
    }
}

const fn word(end: End) -> &'static str {
    match end {
        End::Failed => "fail",
        End::Expired => "expire",
        End::Skipped => "skip",
        End::Replaced => "replace",
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use serde_json::json;

    use super::*;
    use crate::{api::testing::TestApi, reason::StoredReason};

    const PATH: &str = "/v1/apps/shop/messages/preview";

    fn body() -> Value {
        json!({ "to": { "user": "ann" }, "title": "Hello" })
    }

    fn device_with(verdict: Verdict) -> PreviewDevice {
        PreviewDevice {
            user: "ann".into(),
            device: Some("phone".into()),
            provider: Some(ProviderKind::Apns),
            verdict,
            payload: None,
        }
    }

    #[test]
    fn shows_what_a_message_would_do() {
        let until = 1_798_538_400_012;
        let wait = Verdict::Wait {
            until,
            reason: Reason::ProviderUnavailable,
        };
        let failed = Verdict::End {
            end: End::Failed,
            reason: Reason::NoDevice,
        };
        let mut headers = HeaderMap::new();
        headers.insert("apns-priority", HeaderValue::from_static("10"));
        let preview = Preview {
            devices: vec![
                PreviewDevice {
                    payload: Some(0),
                    ..device_with(Verdict::Send)
                },
                device_with(wait),
                PreviewDevice {
                    user: "bob".into(),
                    device: None,
                    provider: None,
                    ..device_with(failed)
                },
            ],
            more: 7,
            counts: PreviewCounts {
                send: 1,
                wait: 1,
                fail: 6,
                expire: 2,
                skip: 0,
                replace: 0,
                reasons: [
                    (Reason::ProviderUnavailable, 1),
                    (Reason::NoDevice, 6),
                    (Reason::Expired, 2),
                ]
                .into(),
            },
            payloads: vec![PreviewPayload {
                provider: ProviderKind::Apns,
                size: 312,
                limit: 4096,
                headers,
                body: json!({ "aps": {} }),
            }],
            assumptions: vec![Assumption::ProviderDecides],
        };
        let explain = |reason| json!(StoredReason::Known(reason).explain());
        let expected = json!({
            "devices": [
                {
                    "user": "ann",
                    "device": "phone",
                    "provider": "apns",
                    "verdict": "send",
                    "at": "now",
                    "payload": 0,
                },
                {
                    "user": "ann",
                    "device": "phone",
                    "provider": "apns",
                    "verdict": "wait",
                    "at": "2026-12-29T10:00:00.012Z",
                    "reason": explain(Reason::ProviderUnavailable),
                },
                {
                    "user": "bob",
                    "device": null,
                    "provider": null,
                    "verdict": "fail",
                    "reason": explain(Reason::NoDevice),
                },
            ],
            "more": 7,
            "counts": {
                "send": 1,
                "wait": 1,
                "fail": 6,
                "expire": 2,
                "reasons": { "provider_unavailable": 1, "no_device": 6, "expired": 2 },
            },
            "payloads": [{
                "provider": "apns",
                "size": 312,
                "limit": 4096,
                "headers": { "apns-priority": "10" },
                "body": { "aps": {} },
            }],
            "assumptions": [{
                "code": "provider_decides",
                "sentence": "The provider can still refuse a message.",
            }],
        });
        assert_eq!(json!(view(&preview)), expected);
    }

    #[tokio::test]
    async fn names_only_the_first_devices_and_stores_nothing() {
        let api = TestApi::new().await;
        let users: Vec<_> = (0..101).map(|number| number.to_string()).collect();
        let message = json!({ "to": { "users": users }, "title": "Hello" });
        let answer = api.send_json("POST", PATH, message).await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body["devices"].as_array().unwrap().len(), 100);
        assert_eq!(answer.body["more"], 1);
        assert_eq!(
            answer.body["counts"]["reasons"],
            json!({ "no_device": 101 })
        );
        assert!(api.messages().await.is_empty());
    }

    #[tokio::test]
    async fn checks_a_message_as_sending_does() {
        let api = TestApi::new().await;
        for (body, code) in [
            (json!({ "to": { "user": "ann" } }), "invalid_request"),
            (json!({ "messages": [body()] }), "invalid_request"),
            (
                json!({ "to": { "users": vec!["a"; 1001] }, "text": "a" }),
                "too_many_recipients",
            ),
        ] {
            let answer = api.send_json("POST", PATH, body).await;
            assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(answer.code(), code);
        }
        api.node.store.close().await;
        let answer = api.send_json("POST", PATH, body()).await;
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn needs_the_permission_to_send() {
        let all = Permission::ALL.iter().copied();
        let others = all.filter(|other| *other != Permission::MessagesSend);
        let api = TestApi::with_permissions(others).await;
        let answer = api.send_json("POST", PATH, body()).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let answer = api
            .send_json("POST", "/v1/apps/bare/messages/preview", body())
            .await;
        assert_eq!(answer.code(), "unknown_app");
    }
}
