//! End-to-end tests for KaiOS (Phase 5E): KaiOS 3/4 (`aes128gcm`), KaiOS 2.5 (`aesgcm` with
//! `Encryption` and `Crypto-Key` headers), non-443 ports, SSRF blocking, 401/timeout device
//! retention, and feature gating.

use serde_json::{Value, json};

use crate::{
    sim::{
        behaviour::{Answer, Behaviour, Ending, Rule, Service},
        subscription::Subscription,
    },
    support::{
        ANN, BOB, Database, Feature, Providers, ServerConfig, WebhookReceiver, device_path,
        message_to, steps, with,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kaios_delivers_aes128gcm_for_3_4_and_aesgcm_for_2_5() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Kaios)
        .start()
        .await;
    let api = server.api();

    // KaiOS 3.0 / 4.0 uses standard RFC 8291 `aes128gcm` by default.
    api.register(ANN, "kaios-3", &providers.kaios(5301, None))
        .await;
    let delivery_v3 = api.deliver(&message_to(ANN)).await;
    assert_eq!(delivery_v3["provider"], "web_push");
    assert_eq!(steps(&delivery_v3), ["sent", "accepted"]);

    // KaiOS 2.5 registers with `encoding: "aesgcm"`.
    api.register(BOB, "kaios-25", &providers.kaios(5302, Some("aesgcm")))
        .await;
    let delivery_v25 = api.deliver(&message_to(BOB)).await;
    assert_eq!(delivery_v25["provider"], "web_push");
    assert_eq!(steps(&delivery_v25), ["sent", "accepted"]);

    let pushes = providers.requests(Service::WebPush);
    assert_eq!(pushes.len(), 2);

    let v3_push = &pushes[0];
    assert_eq!(v3_push.header("content-encoding"), Some("aes128gcm"));
    assert_eq!(v3_push.header("encryption"), None);
    assert_eq!(v3_push.header("crypto-key"), None);
    assert!(v3_push.content["notification"]["title"].is_string());

    let v25_push = &pushes[1];
    assert_eq!(v25_push.header("content-encoding"), Some("aesgcm"));
    assert!(
        v25_push
            .header("encryption")
            .is_some_and(|hdr| hdr.starts_with("salt="))
    );
    assert!(
        v25_push
            .header("crypto-key")
            .is_some_and(|hdr| hdr.starts_with("dh="))
    );
    assert!(v25_push.content["notification"]["title"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kaios_blocks_private_addresses_and_keeps_device_on_401_or_timeout() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Kaios)
        .set(
            "ALLOWED_PRIVATE_ADDRESSES",
            "127.0.0.1/32 host.docker.internal",
        )
        .start()
        .await;
    let api = server.api();

    // Private IP with non-443 port (like KaiOS 8443) is still blocked at registration.
    let path = device_path(ANN, "kaios-private");
    api.put(&path, &providers.kaios_of("10.0.0.1", 5303, Some("aesgcm")))
        .await
        .refused(422, "invalid_request");

    // 401 from KaiOS push server fails with credentials_refused and keeps the device.
    api.register(ANN, "kaios-401", &providers.kaios(5304, Some("aesgcm")))
        .await;
    let dev_401 = Subscription(5304).device();
    providers.follow([Rule::answer(Service::WebPush, Answer::new(401)).device(dev_401)]);
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["sent", "failed credentials_refused"]);
    let device = api.device(ANN, "kaios-401").await.expect(200);
    assert_eq!(device["removed"], Value::Null);

    // Timeout / closed connection with short lifetime fails with no_answer and keeps the device.
    api.register(BOB, "kaios-reset", &providers.kaios(5305, Some("aesgcm")))
        .await;
    let dev_reset = Subscription(5305).device();
    providers.follow([Rule::new(Service::WebPush, Ending::Reset).device(dev_reset)]);
    let msg = with(message_to(BOB), json!({ "expires_in": 5 }));
    let delivery = api.deliver(&msg).await;
    assert_eq!(steps(&delivery), ["sent", "failed no_answer"]);
    let device = api.device(BOB, "kaios-reset").await.expect(200);
    assert_eq!(device["removed"], Value::Null);

    providers.behave(Behaviour::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kaios_feature_off_returns_409_naming_the_setting() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();

    let msg = api
        .put(&device_path(ANN, "kaios-off"), &providers.kaios(5310, None))
        .await
        .refused(409, "feature_off");
    assert!(msg.contains("apps.shop.kaios"), "{msg}");

    // Even with `platform: "web"`, requesting `encoding: "aesgcm"` requires `kaios`.
    let mut browser = providers.browser(5311);
    browser["address"]["web_push"]["encoding"] = json!("aesgcm");
    let msg = api
        .put(&device_path(ANN, "aesgcm-off"), &browser)
        .await
        .refused(409, "feature_off");
    assert!(msg.contains("apps.shop.kaios"), "{msg}");
}
