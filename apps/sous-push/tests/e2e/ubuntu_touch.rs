//! End-to-end tests for Ubuntu Touch (UBports) push provider (Phase 5C).

use serde_json::json;

use crate::{
    sim::{
        behaviour::{Answer, Rule, Service},
        credentials::UBUNTU_TOUCH_APP_ID,
    },
    support::{
        ALL_EVENTS, ANN, BOB, CONTENT_MARKER, Database, Feature, Providers, Server, ServerConfig,
        WebhookReceiver, device_path, eventually, message_to, only_delivery, ubuntu_touch_device,
        ubuntu_touch_token, with,
    },
};

async fn start_ubuntu_touch() -> (Database, Providers, WebhookReceiver, Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(Feature::UbuntuTouch)
        .start()
        .await;
    (database, providers, receiver, server)
}

#[tokio::test]
async fn delivers_rich_and_silent_messages_matching_preview() {
    let (_database, providers, _receiver, server) = start_ubuntu_touch().await;
    let api = server.api();

    api.register(ANN, "ubports-phone", &ubuntu_touch_device(1))
        .await;

    let rich = json!({
        "to": { "user": ANN },
        "title": format!("New chat {CONTENT_MARKER}"),
        "subtitle": "Ada",
        "text": "Are you there?",
        "replace_key": "chat-42",
        "link": "https://shop.example/chat/42",
        "sound": "sounds/ping.ogg",
        "badge": 5,
        "data": { "thread": "42" },
    });

    let preview = api.preview(&rich).await;
    assert_eq!(preview["counts"]["send"], 1);
    let ut_preview = preview["payloads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|payload| payload["provider"] == "ubuntu_touch")
        .expect("ubuntu_touch preview payload");
    assert_eq!(ut_preview["body"]["appid"], UBUNTU_TOUCH_APP_ID);
    assert!(ut_preview["body"].get("token").is_none());
    assert_eq!(
        ut_preview["body"]["data"]["notification"]["card"]["summary"],
        rich["title"]
    );

    let id = api.send(&rich).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let accepted = providers.accepted(Service::UbuntuTouch);
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].path, "/notify");
    assert!(
        accepted[0]
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    );
    let body = &accepted[0].content;
    assert_eq!(body["appid"], UBUNTU_TOUCH_APP_ID);
    assert_eq!(body["token"], ubuntu_touch_token(1));
    assert!(body["expire_on"].as_str().unwrap().ends_with('Z'));
    assert_eq!(body["replace_tag"], body["data"]["notification"]["tag"]);
    assert_eq!(body["data"]["message"]["thread"], "42");
    assert_eq!(body["data"]["message"]["sous_push"]["id"], id);
    let notif = &body["data"]["notification"];
    assert_eq!(notif["card"]["summary"], rich["title"]);
    assert_eq!(notif["card"]["body"], "Ada\nAre you there?");
    assert_eq!(
        notif["card"]["actions"],
        json!(["https://shop.example/chat/42"])
    );
    assert_eq!(notif["card"]["persist"], true);
    assert_eq!(notif["card"]["popup"], true);
    assert_eq!(notif["sound"], "sounds/ping.ogg");
    assert_eq!(notif["vibrate"], true);
    assert_eq!(
        notif["emblem-counter"],
        json!({ "count": 5, "visible": true })
    );

    // Silent update goes out with data.message only and no notification card.
    let silent = json!({
        "to": { "user": ANN },
        "silent": true,
        "data": { "sync": "inbox" }
    });
    let silent_id = api.send(&silent).await;
    let finished = api.finished(&silent_id).await;
    assert_eq!(finished["status"], "accepted");
    let accepted = providers.accepted(Service::UbuntuTouch);
    assert_eq!(accepted.len(), 2);
    assert!(accepted[1].content["data"].get("notification").is_none());
    assert_eq!(accepted[1].content["data"]["message"]["sync"], "inbox");
    assert_eq!(
        accepted[1].content["data"]["message"]["sous_push"]["silent"],
        true
    );

    // Payload exceeding the 2,048-byte UBports data limit is rejected before sending.
    let oversized = with(message_to(ANN), json!({ "text": "x".repeat(2048) }));
    api.post("/v1/apps/shop/messages", &oversized)
        .await
        .refused(422, "payload_too_large");
}

#[tokio::test]
async fn handles_both_413_meanings_unknown_token_unauthorized_and_503_retry() {
    let (_database, providers, receiver, server) = start_ubuntu_touch().await;
    let api = server.api();

    api.register(ANN, "ut-1", &ubuntu_touch_device(10)).await;
    api.register(BOB, "ut-2", &ubuntu_touch_device(11)).await;

    // 413 with error "too-many-pending" fails with device_throttled and keeps device.
    providers.follow([Rule::answer(
        Service::UbuntuTouch,
        Answer::new(413).json(&json!({
            "error": "too-many-pending",
            "message": "Too many pending notifications",
            "extra": { "summary": format!("leaked {CONTENT_MARKER}") }
        })),
    )
    .device(ubuntu_touch_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "failed");
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "device_throttled"
    );
    assert_eq!(
        only_delivery(&finished)["reason"]["answer"],
        "too-many-pending"
    );
    let device = api.get(&device_path(ANN, "ut-1")).await.expect(200);
    assert!(device["removed"].is_null());

    // 413 with error "invalid-request" fails with payload_too_large.
    providers.follow([Rule::answer(
        Service::UbuntuTouch,
        Answer::new(413).json(&json!({
            "error": "invalid-request",
            "message": "Request body too large"
        })),
    )
    .device(ubuntu_touch_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "payload_too_large"
    );

    // 401 unauthorized fails with address_of_other_app and keeps device.
    providers.follow([Rule::answer(
        Service::UbuntuTouch,
        Answer::new(401).json(&json!({
            "error": "unauthorized",
            "message": "Token does not belong to appid"
        })),
    )
    .device(ubuntu_touch_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "address_of_other_app"
    );
    let device = api.get(&device_path(ANN, "ut-1")).await.expect(200);
    assert!(device["removed"].is_null());

    // 400 unknown-token removes the device and emits device.removed.
    providers.follow([Rule::answer(
        Service::UbuntuTouch,
        Answer::new(400).json(&json!({
            "error": "unknown-token",
            "message": "Unknown token"
        })),
    )
    .device(ubuntu_touch_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(only_delivery(&finished)["reason"]["code"], "device_gone");
    let device = api.get(&device_path(ANN, "ut-1")).await.expect(200);
    assert_eq!(device["removed"]["reason"]["code"], "device_gone");
    eventually("device.removed webhook for Ubuntu Touch", async || {
        receiver
            .events("device.removed")
            .into_iter()
            .find(|event| event["data"]["device"] == "ut-1")
    })
    .await;

    // 503 unavailable retries with Retry-After and succeeds on the next attempt.
    providers.follow([Rule::answer(
        Service::UbuntuTouch,
        Answer::new(503).retry_after(1).json(&json!({
            "error": "unavailable",
            "message": "Store temporarily unavailable"
        })),
    )
    .device(ubuntu_touch_token(11))
    .times(1)]);
    let id = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(only_delivery(&finished)["tries"], 2);
}

#[tokio::test]
async fn clear_pending_setting_and_feature_off_behaviour() {
    // clear_pending = true sends clear_pending: true in the request body.
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::UbuntuTouch)
        .shop(|app| app.set("ubuntu_touch", "clear_pending", true))
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "ut-clear", &ubuntu_touch_device(20))
        .await;
    let id = api.send(&message_to(ANN)).await;
    assert_eq!(api.finished(&id).await["status"], "accepted");
    let accepted = providers.accepted(Service::UbuntuTouch);
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].content["clear_pending"], true);
    drop(server);

    // Feature off refuses registration with 409 feature_off naming apps.shop.ubuntu_touch.
    let database = Database::new();
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();
    let message = api
        .put(&device_path(ANN, "ut-off"), &ubuntu_touch_device(21))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.ubuntu_touch"), "{message}");
}
