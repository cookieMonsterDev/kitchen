//! Huawei delivery receipts endpoint (`POST /v1/apps/{app}/huawei-receipts`).

use std::{collections::BTreeMap, sync::Arc};

use aws_lc_rs::hmac;
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    middleware::from_fn_with_state,
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::Deserialize;
use serde_json::json;

use super::{
    Api,
    admission::admit_signed,
    error::ApiError,
    id::Names,
    request::{Text, UnreadRequest},
};
use crate::{
    config::{App, Feature, HarmonyosReceipts},
    message::address_hash,
    model::{Millis, ProviderKind, now},
    providers::AnswerCounts,
};

/// Plenty for the 100 receipt entries Huawei sends at most per request.
const MAX_BODY_BYTES: usize = 256 * 1024;

/// Huawei documents at most 100 status entries per receipt request.
const MAX_STATUSES: usize = 100;

/// Maximum allowed clock skew and transit age for `X-HUAWEI-CALLBACK-ID`.
const MAX_AGE_SECONDS: u64 = 5 * 60;

/// Huawei callback signature header.
const CALLBACK_HEADER: &str = "x-huawei-callback-id";

/// Receipt result codes that indicate a dead token (app uninstalled or token mismatch).
const CODE_DELIVERED: i32 = 0;
const CODE_UNINSTALLED: i32 = 2;
const CODE_TOKEN_MISMATCH: i32 = 5;

/// Mounted outside API-key middleware because Huawei signs requests directly.
pub fn public_routes(api: Arc<Api>) -> Router<Arc<Api>> {
    Router::new()
        .route("/v1/apps/{app}/huawei-receipts", post(receive))
        .route_layer(from_fn_with_state(api, admit_signed))
}

#[derive(Deserialize)]
struct ReceiptBatch<'a> {
    #[serde(borrow)]
    statuses: Vec<StatusEntry<'a>>,
}

#[derive(Deserialize)]
struct StatusEntry<'a> {
    #[serde(borrow, default)]
    token: Option<Text<'a>>,
    #[serde(default, rename = "deliveryStatus")]
    delivery_status: Option<DeliveryStatus>,
    #[serde(default)]
    status: Option<i32>,
    #[serde(default)]
    timestamp: Option<Millis>,
}

#[derive(Clone, Copy, Deserialize)]
struct DeliveryStatus {
    result: i32,
    timestamp: Millis,
}

async fn receive(
    State(api): State<Arc<Api>>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    // Unknown apps get 401 so unauthenticated callers cannot probe configured app names.
    let app = api.apps.get(&*app).ok_or_else(wrong_signature)?;
    let Some(harmonyos) = &app.harmonyos else {
        return Err(feature_off(app, Feature::Harmonyos.setting()));
    };
    let Some(receipts) = &harmonyos.receipts else {
        return Err(feature_off(app, "harmonyos.receipts"));
    };

    let headers = request.headers.clone();
    let body = request.read(MAX_BODY_BYTES).await?;
    let at = now();
    if !is_signed(receipts, &headers, at) {
        return Err(wrong_signature());
    }

    let batch: ReceiptBatch<'_> = body.parse()?;
    if batch.statuses.len() > MAX_STATUSES {
        return Err(ApiError::invalid_request(format!(
            "statuses can have at most {MAX_STATUSES} entries"
        )));
    }

    let mut dead: BTreeMap<&str, Millis> = BTreeMap::new();
    let mut counts = AnswerCounts::default();
    for entry in &batch.statuses {
        let Some(result) = entry
            .delivery_status
            .map(|status| status.result)
            .or(entry.status)
        else {
            continue;
        };
        let reported_at = entry
            .delivery_status
            .map(|status| status.timestamp)
            .or(entry.timestamp)
            .unwrap_or(at);
        // Clamp future timestamps to `now` so a skewed clock cannot erase a fresher registration.
        let not_after = if reported_at > 0 {
            reported_at.min(at)
        } else {
            at
        };

        match result {
            CODE_DELIVERED => counts.accepted += 1,
            CODE_UNINSTALLED => {
                counts.gone += 1;
                if let Some(token) = entry.token.as_deref().filter(|token| !token.is_empty()) {
                    dead.entry(token)
                        .and_modify(|existing| *existing = (*existing).max(not_after))
                        .or_insert(not_after);
                }
            }
            CODE_TOKEN_MISMATCH => {
                counts.gone += 1;
                counts.invalid += 1;
                if let Some(token) = entry.token.as_deref().filter(|token| !token.is_empty()) {
                    dead.entry(token)
                        .and_modify(|existing| *existing = (*existing).max(not_after))
                        .or_insert(not_after);
                }
            }
            _ => counts.others += 1,
        }
    }

    if !dead.is_empty() {
        let mut addresses = Vec::with_capacity(dead.len() * (1 + usize::from(app.hms.is_some())));
        for (token, not_after) in dead {
            addresses.push((
                address_hash(&app.name, ProviderKind::Harmonyos, token),
                not_after,
            ));
            if app.hms.is_some() {
                addresses.push((address_hash(&app.name, ProviderKind::Hms, token), not_after));
            }
        }
        api.node
            .ask(api.node.store.remove_gone_by_hash(addresses))
            .await?;
    }

    if counts != AnswerCounts::default() {
        api.node
            .dispatcher
            .record_receipt_counts(&app.name, ProviderKind::Harmonyos, counts);
    }

    Ok(Json(json!({ "code": "0", "message": "success" })).into_response())
}

fn feature_off(app: &App, setting: &str) -> ApiError {
    ApiError::feature_off("Huawei delivery receipts", &app.name, setting)
}

fn wrong_signature() -> ApiError {
    ApiError::unauthorized("the request has no valid Huawei receipt signature")
}

/// Verifies Huawei's `X-HUAWEI-CALLBACK-ID: timestamp=...; nonce=...; value=...` header where
/// `value = Base64(HMAC-SHA256(key, timestamp + nonce + user))`.
///
/// Newer Huawei receipt keys are Base64-encoded and decoded before HMAC; legacy raw keys are also
/// accepted if Base64 decoding does not match.
fn is_signed(config: &HarmonyosReceipts, headers: &HeaderMap, now: Millis) -> bool {
    let Some(raw) = headers
        .get(CALLBACK_HEADER)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mut timestamp_str = None;
    let mut nonce = None;
    let mut value = None;
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, val)) = part.split_once('=') else {
            return false;
        };
        let (key, val) = (key.trim(), val.trim());
        match key {
            "timestamp" if timestamp_str.is_none() => timestamp_str = Some(val),
            "nonce" if nonce.is_none() => nonce = Some(val),
            "value" if value.is_none() => value = Some(val),
            _ => return false,
        }
    }
    let (Some(timestamp_str), Some(nonce), Some(value)) = (timestamp_str, nonce, value) else {
        return false;
    };
    if nonce.is_empty() {
        return false;
    }
    let Ok(timestamp_num) = timestamp_str.parse::<i64>() else {
        return false;
    };
    // Accept Unix milliseconds (13+ digits) or Unix seconds (10 digits).
    let timestamp_secs = if timestamp_num >= 1_000_000_000_000 {
        timestamp_num / 1000
    } else {
        timestamp_num
    };
    if timestamp_secs.abs_diff(now / 1000) > MAX_AGE_SECONDS {
        return false;
    }
    let Ok(signature) = BASE64_STANDARD.decode(value) else {
        return false;
    };

    let message = format!("{timestamp_str}{nonce}{}", config.user);
    let key_text = config.key.expose();
    if let Ok(decoded_key) = BASE64_STANDARD.decode(key_text)
        && !decoded_key.is_empty()
        && hmac::verify(
            &hmac::Key::new(hmac::HMAC_SHA256, &decoded_key),
            message.as_bytes(),
            &signature,
        )
        .is_ok()
    {
        return true;
    }
    hmac::verify(
        &hmac::Key::new(hmac::HMAC_SHA256, key_text.as_bytes()),
        message.as_bytes(),
        &signature,
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use axum::{
        body::Body,
        extract::Request,
        http::{StatusCode, header},
    };
    use kitchen_config::Secret;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::{TestAnswer, TestApi},
        config::HarmonyosConfig,
        crypto::jwt::RsaKey,
        message::Address,
        model::Platform,
        store::Registration,
        testing::APP,
    };

    const PATH: &str = "/v1/apps/shop/huawei-receipts";
    const USER: &str = "harmony-receipt-user";

    fn b64_key() -> String {
        BASE64_STANDARD.encode("unit-test-huawei-receipt-key-0123")
    }

    fn sign_header(raw_key: &[u8], user: &str, ts: i64, nonce: &str) -> String {
        let msg = format!("{ts}{nonce}{user}");
        let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, raw_key), msg.as_bytes());
        let encoded = BASE64_STANDARD.encode(tag.as_ref());
        format!("timestamp={ts}; nonce={nonce}; value={encoded}")
    }

    async fn api_with_receipts(receipts: Option<HarmonyosReceipts>) -> TestApi {
        TestApi::with(|config| {
            let mut shop = App::for_tests(APP);
            shop.harmonyos = Some(HarmonyosConfig {
                project_id: "harmony-shop-example".into(),
                key_id: "harmony-key-01".into(),
                sub_account: "100200300400".into(),
                key: Arc::new(RsaKey::generate()),
                client_id: None,
                category: "MARKETING".into(),
                receipts,
                max_connections: NonZeroU32::new(8).unwrap(),
                url: "https://push-api.cloud.huawei.com".parse().unwrap(),
            });
            config.apps.insert(APP.into(), shop.into());
        })
        .await
    }

    async fn register_harmonyos(api: &TestApi, user: &str, device: &str, token: &str) -> Millis {
        let registered = api
            .node
            .store
            .register(vec![Registration {
                app: APP.into(),
                user: user.into(),
                device: device.into(),
                platform: Platform::Harmonyos,
                address: Address::Harmonyos {
                    token: token.into(),
                },
                language: None,
                time_zone: None,
                app_version: None,
                version_number: None,
                attributes: None,
                encryption: None,
                replaces: None,
                confirm_hash: None,
            }])
            .await
            .unwrap();
        registered[0].registered_at
    }

    async fn post_receipt(api: &TestApi, signature: Option<&str>, body: Value) -> TestAnswer {
        let mut builder = Request::post(PATH).header(header::CONTENT_TYPE, "application/json");
        if let Some(sig) = signature {
            builder = builder.header(CALLBACK_HEADER, sig);
        }
        api.send(builder.body(Body::from(body.to_string())).unwrap())
            .await
    }

    #[tokio::test]
    async fn refuses_when_harmonyos_or_receipts_is_off() {
        let api = TestApi::new().await;
        let answer = post_receipt(&api, None, json!({ "statuses": [] })).await;
        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "feature_off");
        assert!(answer.message().contains("apps.shop.harmonyos"));

        let api = api_with_receipts(None).await;
        let answer = post_receipt(&api, None, json!({ "statuses": [] })).await;
        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "feature_off");
        assert!(answer.message().contains("apps.shop.harmonyos.receipts"));
    }

    #[tokio::test]
    async fn rejects_missing_invalid_or_expired_signatures() {
        let key_str = b64_key();
        let raw_key = BASE64_STANDARD.decode(&key_str).unwrap();
        let api = api_with_receipts(Some(HarmonyosReceipts {
            user: USER.into(),
            key: Secret::new(&key_str),
        }))
        .await;
        let at = now();
        let body = json!({ "statuses": [] });

        // Missing header.
        let answer = post_receipt(&api, None, body.clone()).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);

        // Wrong key.
        let bad_sig = sign_header(b"wrong-key", USER, at, "n1");
        let answer = post_receipt(&api, Some(&bad_sig), body.clone()).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);

        // Expired timestamp (> 5 min ago).
        let old_sig = sign_header(&raw_key, USER, at - 400_000, "n2");
        let answer = post_receipt(&api, Some(&old_sig), body.clone()).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);

        // Unknown app also gets 401.
        let sig = sign_header(&raw_key, USER, at, "n3");
        let req = Request::post("/v1/apps/other/huawei-receipts")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CALLBACK_HEADER, sig)
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(api.send(req).await.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn removes_dead_tokens_idempotently_and_keeps_reregistered_devices() {
        let key_str = b64_key();
        let raw_key = BASE64_STANDARD.decode(&key_str).unwrap();
        let api = api_with_receipts(Some(HarmonyosReceipts {
            user: USER.into(),
            key: Secret::new(&key_str),
        }))
        .await;

        let t1 = register_harmonyos(&api, "ann", "d1", "tok-uninstalled").await;
        let t2 = register_harmonyos(&api, "ann", "d2", "tok-mismatch").await;
        let t3 = register_harmonyos(&api, "ann", "d3", "tok-reregistered").await;
        let _t4 = register_harmonyos(&api, "ann", "d4", "tok-notif-off").await;

        let at = now().max(t1).max(t2).max(t3) + 10;
        let body = json!({
            "statuses": [
                {
                    "token": "tok-uninstalled",
                    "deliveryStatus": { "result": 2, "timestamp": at }
                },
                {
                    "token": "tok-mismatch",
                    "deliveryStatus": { "result": 5, "timestamp": at }
                },
                {
                    // Older than d3's registration -> must NOT remove d3!
                    "token": "tok-reregistered",
                    "deliveryStatus": { "result": 2, "timestamp": t3 - 1 }
                },
                {
                    // Code 6 (notifications off) is recoverable -> must keep d4!
                    "token": "tok-notif-off",
                    "deliveryStatus": { "result": 6, "timestamp": at }
                }
            ]
        });
        let sig = sign_header(&raw_key, USER, now(), "nonce-1");
        let answer = post_receipt(&api, Some(&sig), body.clone()).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_eq!(answer.body, json!({ "code": "0", "message": "success" }));

        let d1 = api
            .node
            .store
            .device(&APP.into(), "ann", "d1")
            .await
            .unwrap()
            .unwrap();
        assert!(d1.removed.is_some());
        let d2 = api
            .node
            .store
            .device(&APP.into(), "ann", "d2")
            .await
            .unwrap()
            .unwrap();
        assert!(d2.removed.is_some());
        let d3 = api
            .node
            .store
            .device(&APP.into(), "ann", "d3")
            .await
            .unwrap()
            .unwrap();
        assert!(d3.removed.is_none());
        let d4 = api
            .node
            .store
            .device(&APP.into(), "ann", "d4")
            .await
            .unwrap()
            .unwrap();
        assert!(d4.removed.is_none());

        // Sending the exact same receipt again succeeds idempotently.
        let sig2 = sign_header(&raw_key, USER, now(), "nonce-2");
        let repeat = post_receipt(&api, Some(&sig2), body).await;
        assert_eq!(repeat.status, StatusCode::OK);
        assert_eq!(repeat.body, json!({ "code": "0", "message": "success" }));
    }

    #[tokio::test]
    async fn accepts_raw_legacy_key_and_rejects_too_many_statuses() {
        let raw_key = "legacy-plain-receipt-key!";
        let api = api_with_receipts(Some(HarmonyosReceipts {
            user: USER.into(),
            key: Secret::new(raw_key),
        }))
        .await;

        let sig = sign_header(raw_key.as_bytes(), USER, now() / 1000, "nonce-raw");
        let ok = post_receipt(&api, Some(&sig), json!({ "statuses": [] })).await;
        assert_eq!(ok.status, StatusCode::OK);

        let too_many: Vec<Value> = (0..101)
            .map(|i| {
                json!({
                    "token": format!("tok-{i}"),
                    "deliveryStatus": { "result": 0, "timestamp": now() }
                })
            })
            .collect();
        let sig = sign_header(raw_key.as_bytes(), USER, now(), "nonce-many");
        let err = post_receipt(&api, Some(&sig), json!({ "statuses": too_many })).await;
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.code(), "invalid_request");
    }
}
