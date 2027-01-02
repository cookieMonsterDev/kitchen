//! End-to-end tests for Huawei HMS Push Kit v1 (Phase 5A).

use serde_json::{Value, json};

use crate::{
    sim::{
        behaviour::{Answer, Rule, Service},
        credentials::HMS_CLIENT_ID,
    },
    support::{
        ALL_EVENTS, ANN, BOB, CONTENT_MARKER, Database, Feature, Providers, Server, ServerConfig,
        WebhookReceiver, device_path, eventually, hms_device, hms_token, message_to, only_delivery,
        with,
    },
};

async fn start_hms() -> (Database, Providers, WebhookReceiver, Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(Feature::Hms)
        .start()
        .await;
    (database, providers, receiver, server)
}

#[tokio::test]
async fn delivers_notification_rich_and_silent_messages_matching_preview() {
    let (_database, providers, _receiver, server) = start_hms().await;
    let api = server.api();

    api.register(ANN, "huawei-p40", &hms_device(1)).await;

    let rich = json!({
        "to": { "user": ANN },
        "title": format!("Order ready {CONTENT_MARKER}"),
        "subtitle": "Counter 2",
        "text": "Pickup before 18:00.",
        "category": "orders",
        "replace_key": "order-42",
        "link": "https://shop.example/orders/42",
        "image": "https://cdn.shop.example/orders/42.png",
        "sound": "chime",
        "actions": [
            { "id": "open", "title": "View order", "link": "https://shop.example/orders/42" },
            { "id": "dismiss", "title": "Dismiss" }
        ],
        "data": { "order": "42" },
    });

    let preview = api.preview(&rich).await;
    assert_eq!(preview["counts"]["send"], 1);
    let hms_preview = preview["payloads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|payload| payload["provider"] == "hms")
        .expect("hms preview payload");
    assert_eq!(
        hms_preview["body"]["message"]["android"]["notification"]["title"],
        rich["title"]
    );
    assert!(hms_preview["body"]["message"].get("token").is_none());

    let id = api.send(&rich).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let accepted = providers.accepted(Service::Hms);
    assert_eq!(accepted.len(), 1);
    assert_eq!(
        accepted[0].path,
        format!("/v1/{HMS_CLIENT_ID}/messages:send")
    );
    assert_eq!(
        accepted[0].content["message"]["token"],
        json!([hms_token(1)])
    );
    let notif = &accepted[0].content["message"]["android"]["notification"];
    assert_eq!(notif["title"], rich["title"]);
    assert_eq!(notif["body"], "Counter 2\nPickup before 18:00.");
    assert_eq!(notif["image"], "https://cdn.shop.example/orders/42.png");
    assert_eq!(notif["sound"], "chime");
    assert_eq!(notif["default_sound"], false);
    assert_eq!(notif["channel_id"], "orders");
    assert_eq!(
        notif["click_action"],
        json!({ "type": 2, "url": "https://shop.example/orders/42" })
    );
    assert_eq!(
        notif["buttons"],
        json!([
            { "name": "View order", "action_type": 0 },
            { "name": "Dismiss", "action_type": 0 }
        ])
    );
    let data: Value =
        serde_json::from_str(accepted[0].content["message"]["data"].as_str().unwrap()).unwrap();
    assert_eq!(data["order"], "42");
    assert_eq!(data["sous_push"]["id"], id);
    assert_eq!(data["sous_push"]["actions"][0]["id"], "open");

    // Silent update goes out as a data-only message with NORMAL urgency.
    let silent = json!({
        "to": { "user": ANN },
        "silent": true,
        "data": { "sync": "inbox" }
    });
    let silent_id = api.send(&silent).await;
    let finished = api.finished(&silent_id).await;
    assert_eq!(finished["status"], "accepted");
    let accepted = providers.accepted(Service::Hms);
    assert_eq!(accepted.len(), 2);
    assert!(
        accepted[1].content["message"]["android"]
            .get("notification")
            .is_none()
    );
    assert_eq!(
        accepted[1].content["message"]["android"]["urgency"],
        "NORMAL"
    );
    let data: Value =
        serde_json::from_str(accepted[1].content["message"]["data"].as_str().unwrap()).unwrap();
    assert_eq!(data["sync"], "inbox");
    assert_eq!(data["sous_push"]["silent"], true);
}

#[tokio::test]
async fn handles_hms_error_codes_dead_tokens_and_token_renewal() {
    let (_database, providers, receiver, server) = start_hms().await;
    let api = server.api();

    api.register(ANN, "huawei-1", &hms_device(10)).await;
    api.register(BOB, "huawei-2", &hms_device(11)).await;

    // 80300007 (all tokens invalid) fails delivery with address_invalid and keeps the device.
    providers.follow([Rule::answer(
        Service::Hms,
        Answer::new(200).json(&json!({
            "code": "80300007",
            "msg": "All the tokens are invalid",
            "requestId": "req-invalid"
        })),
    )
    .device(hms_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "failed");
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "address_invalid"
    );
    let device = api.get(&device_path(ANN, "huawei-1")).await.expect(200);
    assert!(device["removed"].is_null());

    // 80100016 (sensitive content) fails with content_refused and keeps the device.
    providers.follow([Rule::answer(
        Service::Hms,
        Answer::new(200).json(&json!({
            "code": "80100016",
            "msg": "Sensitive content",
            "requestId": "req-sensitive"
        })),
    )
    .device(hms_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "content_refused"
    );

    // 80100000 listing our token in illegal_tokens removes the device and emits device.removed.
    let gone_msg = json!({
        "success": 0,
        "failure": 1,
        "illegal_tokens": [hms_token(10)],
    })
    .to_string();
    providers.follow([Rule::answer(
        Service::Hms,
        Answer::new(200).json(&json!({
            "code": "80100000",
            "msg": gone_msg,
            "requestId": "req-gone"
        })),
    )
    .device(hms_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(only_delivery(&finished)["reason"]["code"], "device_gone");
    let device = api.get(&device_path(ANN, "huawei-1")).await.expect(200);
    assert_eq!(device["removed"]["reason"]["code"], "device_gone");
    eventually("device.removed webhook for HMS", async || {
        receiver
            .events("device.removed")
            .into_iter()
            .find(|event| event["data"]["device"] == "huawei-1")
    })
    .await;

    // 80200003 (token expired): forget token in simulator -> single OAuth login renewal serves all
    // concurrent messages.
    providers.follow([]);
    let logins_before = providers.requests(Service::HmsLogin).len();
    assert_eq!(logins_before, 1);

    providers.forget_access_tokens();
    let msg_a = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    let msg_b = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    assert_eq!(api.finished(&msg_a).await["status"], "accepted");
    assert_eq!(api.finished(&msg_b).await["status"], "accepted");
    assert_eq!(
        providers.requests(Service::HmsLogin).len(),
        logins_before + 1,
        "access token should be renewed once for concurrent requests"
    );
    // Clear expected expired-token simulator note so Providers::drop stays clean.
    let _ = providers.take_notes();
}

#[tokio::test]
async fn refuses_hms_devices_when_feature_is_off_and_runs_no_login() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();

    let message = api
        .put(&device_path(ANN, "huawei-off"), &hms_device(20))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.hms"), "{message}");
    assert!(
        providers.requests(Service::HmsLogin).is_empty(),
        "no OAuth login when HMS is off"
    );
}
