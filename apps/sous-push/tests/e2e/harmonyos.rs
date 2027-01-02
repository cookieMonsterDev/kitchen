//! End-to-end tests for Huawei HarmonyOS 5+ Push Kit v3 and signed delivery receipts (Phase 5B).

use jiff::Timestamp;
use reqwest::Method;
use serde_json::{Value, json};

use crate::{
    sim::{
        behaviour::{Answer, Rule, Service},
        credentials::{HARMONYOS_PROJECT_ID, HARMONYOS_RECEIPT_USER, harmonyos_receipt_key},
        harmonyos::{receipt_body, receipt_signature},
    },
    support::{
        ALL_EVENTS, ANN, BOB, CONTENT_MARKER, Database, Feature, Providers, Server, ServerConfig,
        WebhookReceiver, device_path, eventually, harmonyos_device, harmonyos_token, message_to,
        only_delivery, with,
    },
};

const RECEIPTS_PATH: &str = "/v1/apps/shop/huawei-receipts";

async fn start_harmonyos() -> (Database, Providers, WebhookReceiver, Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(Feature::Harmonyos)
        .start()
        .await;
    (database, providers, receiver, server)
}

#[tokio::test]
async fn delivers_notification_and_background_messages_matching_preview() {
    let (_database, providers, _receiver, server) = start_harmonyos().await;
    let api = server.api();

    api.register(ANN, "mate-70", &harmonyos_device(1)).await;

    let msg = json!({
        "to": { "user": ANN },
        "title": format!("Package delivered {CONTENT_MARKER}"),
        "subtitle": "Front door",
        "text": "Left with reception.",
        "category": "express",
        "replace_key": "parcel-99",
        "link": "https://shop.example/parcels/99",
        "image": "https://cdn.shop.example/parcels/99.png",
        "badge": 4,
        "sound": "bell.mp3",
        "data": { "parcel": "99" },
    });

    let preview = api.preview(&msg).await;
    assert_eq!(preview["counts"]["send"], 1);
    let harmony_preview = preview["payloads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|payload| payload["provider"] == "harmonyos")
        .expect("harmonyos preview payload");
    assert_eq!(
        harmony_preview["body"]["payload"]["notification"]["category"],
        "EXPRESS"
    );
    assert!(harmony_preview["body"].get("target").is_none());

    let id = api.send(&msg).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let accepted = providers.accepted(Service::Harmonyos);
    assert_eq!(accepted.len(), 1);
    assert_eq!(
        accepted[0].path,
        format!("/v3/{HARMONYOS_PROJECT_ID}/messages:send")
    );
    assert_eq!(accepted[0].header("push-type"), Some("0"));
    assert_eq!(
        accepted[0].content["target"]["token"],
        json!([harmonyos_token(1)])
    );
    let notif = &accepted[0].content["payload"]["notification"];
    assert_eq!(notif["category"], "EXPRESS");
    assert_eq!(notif["title"], msg["title"]);
    assert_eq!(notif["body"], "Front door\nLeft with reception.");
    assert_eq!(notif["appMessageId"], id);
    assert_eq!(notif["badge"], json!({ "setNum": 4 }));
    assert_eq!(notif["sound"], "bell.mp3");
    assert!(notif.get("image").is_none());
    assert_eq!(notif["clickAction"]["actionType"], 0);
    assert_eq!(notif["clickAction"]["data"]["parcel"], "99");
    assert_eq!(notif["clickAction"]["data"]["sous_push"]["id"], id);
    let first_notify_id = notif["notifyId"].as_u64().unwrap();

    // Another message with the same replace_key produces the exact same notifyId.
    let second_id = api
        .send(&with(
            message_to(ANN),
            json!({ "replace_key": "parcel-99" }),
        ))
        .await;
    assert_eq!(api.finished(&second_id).await["status"], "accepted");
    let accepted = providers.accepted(Service::Harmonyos);
    assert_eq!(accepted.len(), 2);
    assert_eq!(
        accepted[1].content["payload"]["notification"]["notifyId"].as_u64(),
        Some(first_notify_id)
    );

    // Silent update goes out as push-type: 6 background message.
    let silent = json!({
        "to": { "user": ANN },
        "silent": true,
        "data": { "sync": "inbox" }
    });
    let silent_id = api.send(&silent).await;
    assert_eq!(api.finished(&silent_id).await["status"], "accepted");
    let accepted = providers.accepted(Service::Harmonyos);
    assert_eq!(accepted.len(), 3);
    assert_eq!(accepted[2].header("push-type"), Some("6"));
    let extra: Value = serde_json::from_str(
        accepted[2].content["payload"]["extraData"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(extra["sync"], "inbox");
    assert_eq!(extra["sous_push"]["silent"], true);
}

#[tokio::test]
async fn handles_harmonyos_error_codes_and_jwt_renewal() {
    let (_database, providers, receiver, server) = start_harmonyos().await;
    let api = server.api();

    api.register(ANN, "mate-1", &harmonyos_device(10)).await;
    api.register(BOB, "mate-2", &harmonyos_device(11)).await;

    // 80300007 with noRight -> fails with address_of_other_app and keeps device.
    let no_right_msg = json!({
        "illegalTokens": { "noRight": [harmonyos_token(10)] },
        "success": 0,
        "failure": 1,
    })
    .to_string();
    providers.follow([Rule::answer(
        Service::Harmonyos,
        Answer::new(200).json(&json!({
            "code": "80300007",
            "msg": no_right_msg,
            "requestId": "req-noright"
        })),
    )
    .device(harmonyos_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "address_of_other_app"
    );
    let device = api.get(&device_path(ANN, "mate-1")).await.expect(200);
    assert!(device["removed"].is_null());

    // 80100000 with tokenFormatError -> removes device and emits device.removed.
    let bad_fmt_msg = json!({
        "illegalTokens": { "tokenFormatError": [harmonyos_token(10)] },
        "success": 0,
        "failure": 1,
    })
    .to_string();
    providers.follow([Rule::answer(
        Service::Harmonyos,
        Answer::new(200).json(&json!({
            "code": "80100000",
            "msg": bad_fmt_msg,
            "requestId": "req-fmt"
        })),
    )
    .device(harmonyos_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(only_delivery(&finished)["reason"]["code"], "device_gone");
    let device = api.get(&device_path(ANN, "mate-1")).await.expect(200);
    assert_eq!(device["removed"]["reason"]["code"], "device_gone");
    eventually("device.removed webhook for HarmonyOS", async || {
        receiver
            .events("device.removed")
            .into_iter()
            .find(|event| event["data"]["device"] == "mate-1")
    })
    .await;

    // 80200005 (JWT expired) triggers re-signing a fresh PS256 JWT and retrying to acceptance.
    providers.follow([Rule::answer(
        Service::Harmonyos,
        Answer::new(401).json(&json!({
            "code": "80200005",
            "msg": "JWT expired",
            "requestId": "req-expired"
        })),
    )
    .times(1)]);
    let id = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    let requests = providers.requests(Service::Harmonyos);
    assert!(requests.len() >= 2);
}

#[tokio::test]
async fn verifies_huawei_receipts_and_removes_only_stale_dead_tokens() {
    let (_database, _providers, receiver, server) = start_harmonyos().await;
    let api = server.api();
    let public = server.api_with("");
    let key = harmonyos_receipt_key();

    api.register(ANN, "uninstalled", &harmonyos_device(30))
        .await;
    let rereg = api
        .put(&device_path(ANN, "reregistered"), &harmonyos_device(31))
        .await
        .expect(201);
    let rereg_ms = rereg["registered_at"]
        .as_str()
        .unwrap()
        .parse::<Timestamp>()
        .unwrap()
        .as_millisecond();
    api.register(ANN, "notif-off", &harmonyos_device(32)).await;

    let now_ms = Timestamp::now().as_millisecond();
    let body = receipt_body(&[
        (&harmonyos_token(30), 2, now_ms),
        // Timestamp older than device registration -> must keep device!
        (&harmonyos_token(31), 5, rereg_ms - 10),
        // Code 6 (notifications off) is recoverable -> must keep device!
        (&harmonyos_token(32), 6, now_ms),
    ]);

    // Bad signature is rejected with 401 and removes nothing.
    let bad_sig = receipt_signature("wrong-key", HARMONYOS_RECEIPT_USER, now_ms, "bad");
    let denied = public
        .call(
            Method::POST,
            RECEIPTS_PATH,
            &[("x-huawei-callback-id", &bad_sig)],
            Some(body.to_string()),
        )
        .await;
    assert_eq!(denied.status, 401);
    assert!(api.get(&device_path(ANN, "uninstalled")).await.expect(200)["removed"].is_null());

    // Valid signature removes uninstalled device, keeps re-registered and notif-off devices.
    let good_sig = receipt_signature(&key, HARMONYOS_RECEIPT_USER, now_ms, "n1");
    let ok = public
        .call(
            Method::POST,
            RECEIPTS_PATH,
            &[("x-huawei-callback-id", &good_sig)],
            Some(body.to_string()),
        )
        .await
        .expect(200);
    assert_eq!(ok, json!({ "code": "0", "message": "success" }));

    assert_eq!(
        api.get(&device_path(ANN, "uninstalled")).await.expect(200)["removed"]["reason"]["code"],
        "device_gone"
    );
    assert!(api.get(&device_path(ANN, "reregistered")).await.expect(200)["removed"].is_null());
    assert!(api.get(&device_path(ANN, "notif-off")).await.expect(200)["removed"].is_null());
    eventually("device.removed from receipt", async || {
        receiver
            .events("device.removed")
            .into_iter()
            .find(|event| event["data"]["device"] == "uninstalled")
    })
    .await;

    // Duplicate receipt is idempotent and emits no second device.removed event.
    let sig2 = receipt_signature(&key, HARMONYOS_RECEIPT_USER, now_ms, "n2");
    let repeat = public
        .call(
            Method::POST,
            RECEIPTS_PATH,
            &[("x-huawei-callback-id", &sig2)],
            Some(body.to_string()),
        )
        .await
        .expect(200);
    assert_eq!(repeat, json!({ "code": "0", "message": "success" }));
    let removed_events: Vec<_> = receiver
        .events("device.removed")
        .into_iter()
        .filter(|event| event["data"]["device"] == "uninstalled")
        .collect();
    assert_eq!(removed_events.len(), 1);
}

#[tokio::test]
async fn refuses_harmonyos_and_receipts_when_feature_is_off() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();
    let public = server.api_with("");

    let message = api
        .put(&device_path(ANN, "mate-off"), &harmonyos_device(40))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.harmonyos"), "{message}");

    let message = public
        .post(RECEIPTS_PATH, &json!({ "statuses": [] }))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.harmonyos"), "{message}");
}
