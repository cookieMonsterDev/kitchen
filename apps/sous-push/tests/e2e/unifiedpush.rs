//! End-to-end tests for UnifiedPush (Phase 5E): standard Web Push delivery, HTTP/1.1 distributors,
//! 2xx acceptance, 507 retry, SSRF blocking, `known_servers`, endpoint confirmation, and feature
//! gating.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::{
    sim::{
        behaviour::{Answer, Behaviour, Rule, Service},
        subscription::Subscription,
    },
    support::{
        ANN, BOB, Database, Feature, Providers, ServerConfig, WebhookReceiver, client_token,
        device_path, eventually, message_to, only_delivery, steps, text, with,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_push_delivers_aes128gcm_and_accepts_any_2xx() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::UnifiedPush)
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "up-phone", &providers.unified_push(5101))
        .await;

    for status in [200, 201, 204] {
        providers.follow([Rule::answer(Service::WebPush, Answer::new(status))]);
        let delivery = api.deliver(&message_to(ANN)).await;
        assert_eq!(delivery["provider"], "web_push", "status {status}");
        assert_eq!(steps(&delivery), ["sent", "accepted"], "status {status}");
    }

    let pushes = providers.requests(Service::WebPush);
    assert_eq!(pushes.len(), 3);
    for push in &pushes {
        assert_eq!(push.header("content-encoding"), Some("aes128gcm"));
        assert!(push.content["notification"]["title"].is_string());
    }
    providers.behave(Behaviour::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_push_works_with_http1_distributor_and_retries_507() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::UnifiedPush)
        .start()
        .await;
    let api = server.api();
    api.register(
        ANN,
        "ntfy-phone",
        &providers.unified_push_at_small_server(5102),
    )
    .await;

    // First try returns 507 Insufficient Storage (e.g. ntfy 50701: no active subscriber yet) with
    // Retry-After: 1s. sous-push retries and delivers without removing the device.
    let device_name = Subscription(5102).device();
    providers.follow([
        Rule::answer(Service::WebPush, Answer::new(507).retry_after(1))
            .device(device_name)
            .times(1),
    ]);

    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(delivery["status"], "accepted");
    assert_eq!(
        steps(&delivery),
        [
            "sent",
            "waiting provider_unavailable",
            "retried",
            "accepted"
        ]
    );
    let device = api.device(ANN, "ntfy-phone").await.expect(200);
    assert_eq!(device["removed"], Value::Null);

    // Subsequent pushes reuse the HTTP/1.1 connection cleanly.
    for _ in 0..2 {
        assert_eq!(api.deliver(&message_to(ANN)).await["status"], "accepted");
    }
    let pushes = providers.requests(Service::WebPush);
    let connections: BTreeSet<_> = pushes.iter().map(|push| push.connection).collect();
    assert_eq!(pushes.len(), 4);
    assert_eq!(connections.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_push_blocks_private_addresses() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::UnifiedPush)
        .set(
            "ALLOWED_PRIVATE_ADDRESSES",
            "127.0.0.1/32 host.docker.internal",
        )
        .start()
        .await;
    let api = server.api();
    let path = device_path(ANN, "private-up");

    for host in ["10.0.0.1", "169.254.169.254", "[::1]", "[::ffff:10.0.0.1]"] {
        let device = providers.unified_push_of(host, 5103);
        api.put(&path, &device)
            .await
            .refused(422, "invalid_request");
    }

    // DNS name resolving to ::1 is blocked at connection time without leaking the address.
    api.register(
        ANN,
        "private-up",
        &providers.unified_push_of("localhost", 5103),
    )
    .await;
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["failed endpoint_blocked"]);
    assert!(!delivery.to_string().contains("::1"));
    assert!(providers.requests(Service::WebPush).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn known_servers_bypass_the_16_place_stranger_limit() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let known_origin = providers.web_push_origin();

    // First, WITHOUT `known_servers`, the simulator host is treated as a stranger (16 places).
    // Previewing a message to 24 devices on that host marks devices past 16 as waiting.
    let server_stranger = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::UnifiedPush)
        .start()
        .await;
    let api = server_stranger.api();
    let mut users = Vec::new();
    for i in 0..24_u32 {
        let u = format!("up-cap-{i}");
        api.register(&u, "phone", &providers.unified_push(5200 + i))
            .await;
        users.push(u);
    }
    let body = json!({
        "to": { "users": users },
        "title": "Cap test",
        "text": "Checking 16-place limit",
    });
    let stranger_preview = api
        .post("/v1/apps/shop/messages/preview", &body)
        .await
        .expect(200);
    assert!(
        stranger_preview["counts"]["wait"].as_u64().unwrap_or(0) > 0,
        "unknown push server should cap at 16 places: {stranger_preview}"
    );
    server_stranger.stop();

    // Now configure the same origin in `unified_push.known_servers`: all 24 devices send without
    // hitting the 16-place stranger cap.
    let server_known = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::UnifiedPush)
        .shop(|shop| shop.set("unified_push", "known_servers", json!([known_origin])))
        .start()
        .await;
    let api = server_known.api();
    let known_preview = api
        .post("/v1/apps/shop/messages/preview", &body)
        .await
        .expect(200);
    assert_eq!(
        known_preview["counts"]["send"],
        json!(24),
        "{known_preview}"
    );
    assert_eq!(known_preview["counts"]["wait"], json!(0), "{known_preview}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_confirmation_gates_delivery_until_client_returns_code() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|shop| shop.set("unified_push", "confirm", true))
        .start()
        .await;
    let api = server.api();
    let ann_client = server.api_with(&client_token(ANN, json!({})));
    let bob_client = server.api_with(&client_token(BOB, json!({})));

    // Registering a UnifiedPush device queues a confirmation push carrying `sous_push.confirm`.
    let before = providers.requests(Service::WebPush).len();
    api.register(ANN, "up-confirm", &providers.unified_push(5110))
        .await;
    let confirm_push = eventually("confirmation push arrives", async || {
        providers
            .requests(Service::WebPush)
            .into_iter()
            .skip(before)
            .find(|req| req.content["notification"]["data"]["sous_push"]["confirm"].is_string())
    })
    .await;
    let code =
        text(&confirm_push.content["notification"]["data"]["sous_push"]["confirm"]).to_owned();
    assert!(!code.is_empty());

    // Preview and real sending skip regular messages with `endpoint_not_confirmed`.
    let preview = api
        .post("/v1/apps/shop/messages/preview", &message_to(ANN))
        .await
        .expect(200);
    assert_eq!(preview["counts"]["skip"], json!(1), "{preview}");
    assert_eq!(
        preview["counts"]["reasons"]["endpoint_not_confirmed"],
        json!(1)
    );

    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "skipped");
    assert_eq!(
        steps(&only_delivery(&finished)),
        ["skipped endpoint_not_confirmed"]
    );

    // Wrong code is rejected cleanly and keeps the device unconfirmed.
    ann_client
        .post(
            "/v1/client/devices/up-confirm/confirm",
            &json!({ "code": "not-the-right-code" }),
        )
        .await
        .refused(422, "invalid_request");

    // Another user's token cannot confirm ANN's device.
    bob_client
        .post(
            "/v1/client/devices/up-confirm/confirm",
            &json!({ "code": code }),
        )
        .await
        .refused(404, "not_found");

    // The client returns the real code -> 204 No Content.
    ann_client
        .post(
            "/v1/client/devices/up-confirm/confirm",
            &json!({ "code": code }),
        )
        .await
        .expect(204);

    // Regular messages are now delivered and accepted!
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["sent", "accepted"]);

    // Re-registering the SAME endpoint stays confirmed without sending another confirmation push.
    let before_rereg = providers.requests(Service::WebPush).len();
    api.register(ANN, "up-confirm", &providers.unified_push(5110))
        .await;
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["sent", "accepted"]);
    assert_eq!(providers.requests(Service::WebPush).len(), before_rereg + 1);

    // Registering a NEW endpoint re-triggers confirmation.
    let before_new = providers.requests(Service::WebPush).len();
    api.register(ANN, "up-confirm", &providers.unified_push(5111))
        .await;
    let confirm_push2 = eventually("second confirmation push arrives", async || {
        providers
            .requests(Service::WebPush)
            .into_iter()
            .skip(before_new)
            .find(|req| req.content["notification"]["data"]["sous_push"]["confirm"].is_string())
    })
    .await;
    let code2 =
        text(&confirm_push2.content["notification"]["data"]["sous_push"]["confirm"]).to_owned();
    assert_ne!(code2, code);
    let skipped = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&skipped), ["skipped endpoint_not_confirmed"]);

    ann_client
        .post(
            "/v1/client/devices/up-confirm/confirm",
            &json!({ "code": code2 }),
        )
        .await
        .expect(204);
    let delivered = api
        .deliver(&with(message_to(ANN), json!({ "urgency": "normal" })))
        .await;
    assert_eq!(steps(&delivered), ["sent", "accepted"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feature_off_returns_409_naming_the_setting() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;

    // With `unified_push` completely off:
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();
    let ann_client = server.api_with(&client_token(ANN, json!({})));
    let msg = api
        .put(&device_path(ANN, "up-off"), &providers.unified_push(5120))
        .await
        .refused(409, "feature_off");
    assert!(msg.contains("apps.shop.unified_push"), "{msg}");
    let msg = ann_client
        .post(
            "/v1/client/devices/up-off/confirm",
            &json!({ "code": "abc" }),
        )
        .await
        .refused(409, "feature_off");
    assert!(msg.contains("apps.shop.unified_push"), "{msg}");
    server.stop();

    // With `unified_push` on, `confirm = false`:
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::UnifiedPush)
        .start()
        .await;
    let ann_client = server.api_with(&client_token(ANN, json!({})));
    let msg = ann_client
        .post(
            "/v1/client/devices/up-off/confirm",
            &json!({ "code": "abc" }),
        )
        .await
        .refused(409, "feature_off");
    assert!(msg.contains("apps.shop.unified_push.confirm"), "{msg}");
}
