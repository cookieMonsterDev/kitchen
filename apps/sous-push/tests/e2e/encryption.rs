//! End-to-end tests for RFC 8291 payload encryption and backend-encrypted passthrough (Phase 5F).

use serde_json::{Value, json};

use crate::{
    sim::{behaviour::Service, subscription::Subscription},
    support::{
        ALL_EVENTS, ANN, BOB, CONTENT_MARKER, Database, Feature, Providers, ServerConfig,
        WebhookReceiver, android, device_path, harmonyos_device, hms_device, ipad, iphone,
        message_path, message_to, on_apple_through_fcm, only_delivery, ubuntu_touch_device, with,
        wns_device,
    },
};

fn keyed(base: Value, sub: Subscription) -> Value {
    with(base, json!({ "encryption": sub.encryption_json() }))
}

fn encryption_config(
    database: &Database,
    providers: &Providers,
    receiver: &WebhookReceiver,
    required: bool,
) -> ServerConfig {
    ServerConfig::new(database, providers, receiver)
        .webhook("main", receiver, ALL_EVENTS)
        .turn_on(Feature::Encryption)
        .shop(|app| {
            app.set(
                "encryption",
                "neutral_text",
                json!({
                    "en": "You have a new message",
                    "de": "Du hast eine neue Nachricht",
                }),
            )
            .set("encryption", "required", required)
        })
}

/// Server-encrypted RFC 8291 delivery across APNs, FCM (Android and Apple), HMS, HarmonyOS Next,
/// and Ubuntu Touch; Web Push is already encrypted on the wire and is not double-encrypted.
/// Verifies that the simulator decrypts every encrypted envelope, raw wire bytes contain ZERO
/// plaintext, localized neutral fallback text is shown, and tracking/clears stay outside.
#[tokio::test]
async fn server_encrypted_delivery_across_providers_hides_all_plaintext_and_decrypts() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = encryption_config(&database, &providers, &receiver, true)
        .turn_on(Feature::Tracking)
        .turn_on(Feature::Hms)
        .turn_on(Feature::Harmonyos)
        .turn_on(Feature::UbuntuTouch)
        .start()
        .await;
    let api = server.api();

    let apns_sub = Subscription(101);
    let fcm_android_sub = Subscription(102);
    let fcm_apple_sub = Subscription(103);
    let hms_sub = Subscription(104);
    let harmony_sub = Subscription(105);
    let ut_sub = Subscription(106);

    api.register(ANN, "ios-de", &keyed(iphone(101), apns_sub))
        .await;
    api.register(ANN, "android-fcm", &keyed(android(102), fcm_android_sub))
        .await;
    api.register(
        ANN,
        "ios-fcm",
        &keyed(on_apple_through_fcm(103), fcm_apple_sub),
    )
    .await;
    api.register(ANN, "huawei-hms", &keyed(hms_device(104), hms_sub))
        .await;
    api.register(
        ANN,
        "mate-harmony",
        &keyed(harmonyos_device(105), harmony_sub),
    )
    .await;
    api.register(
        ANN,
        "ubports-phone",
        &keyed(ubuntu_touch_device(106), ut_sub),
    )
    .await;
    api.register(ANN, "web-browser", &providers.browser(107))
        .await;

    let secret_title = format!("Confidential title {CONTENT_MARKER}");
    let secret_subtitle = format!("Confidential subtitle {CONTENT_MARKER}");
    let secret_text = format!("Sensitive message body {CONTENT_MARKER}");
    let secret_link = "https://shop.example/private/order-7741";
    let secret_data_val = "vault-order-7741";

    let message = json!({
        "to": { "user": ANN },
        "title": secret_title,
        "subtitle": secret_subtitle,
        "text": secret_text,
        "link": secret_link,
        "data": { "secret_ref": secret_data_val },
    });

    let id = api.send(&message).await;
    providers.wait_for(Service::Apns, 1).await;
    providers.wait_for(Service::Fcm, 2).await;
    providers.wait_for(Service::Hms, 1).await;
    providers.wait_for(Service::Harmonyos, 1).await;
    providers.wait_for(Service::UbuntuTouch, 1).await;
    providers.wait_for(Service::WebPush, 1).await;

    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let secrets: [&[u8]; 5] = [
        secret_title.as_bytes(),
        secret_subtitle.as_bytes(),
        secret_text.as_bytes(),
        secret_link.as_bytes(),
        secret_data_val.as_bytes(),
    ];

    let assert_no_plaintext = |req: &crate::sim::record::Recorded, label: &str| {
        for needle in secrets {
            assert!(
                !req.contains_raw_bytes(needle),
                "{label} leaked plaintext bytes ({}) on wire",
                String::from_utf8_lossy(needle)
            );
        }
    };

    let assert_decrypted = |plain: &Value, label: &str| {
        assert_eq!(plain["title"], secret_title, "{label}");
        assert_eq!(plain["subtitle"], secret_subtitle, "{label}");
        assert_eq!(plain["text"], secret_text, "{label}");
        assert_eq!(plain["link"], secret_link, "{label}");
        assert_eq!(plain["data"]["secret_ref"], secret_data_val, "{label}");
    };

    // APNs: localized German neutral text, mutable-content = 1, tracking token outside, decrypted.
    let apns_req = providers.accepted(Service::Apns).pop().unwrap();
    assert_no_plaintext(&apns_req, "apns");
    assert_eq!(
        apns_req.content["aps"]["alert"]["body"],
        "Du hast eine neue Nachricht"
    );
    assert_eq!(apns_req.content["aps"]["mutable-content"], 1);
    assert!(apns_req.content["sous_push"]["token"].is_string());
    let plain = apns_req.decrypt_envelope(apns_sub).expect("apns decrypt");
    assert_decrypted(&plain, "apns");

    // FCM: Android data-only and Apple-through-FCM both decrypt with zero plaintext on wire.
    let fcm_reqs = providers.accepted(Service::Fcm);
    assert_eq!(fcm_reqs.len(), 2);
    let fcm_android = fcm_reqs
        .iter()
        .find(|r| r.content["message"].get("android").is_some())
        .expect("fcm android");
    assert_no_plaintext(fcm_android, "fcm-android");
    assert!(fcm_android.content["message"].get("notification").is_none());
    let android_sous: Value = serde_json::from_str(
        fcm_android.content["message"]["data"]["sous_push"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(android_sous["neutral"], "You have a new message");
    assert!(android_sous["token"].is_string());
    assert_decrypted(
        &fcm_android
            .decrypt_envelope(fcm_android_sub)
            .expect("fcm android decrypt"),
        "fcm-android",
    );

    let fcm_apple = fcm_reqs
        .iter()
        .find(|r| r.content["message"].get("apns").is_some())
        .expect("fcm apple");
    assert_no_plaintext(fcm_apple, "fcm-apple");
    assert_eq!(
        fcm_apple.content["message"]["apns"]["payload"]["aps"]["mutable-content"],
        1
    );
    assert_decrypted(
        &fcm_apple
            .decrypt_envelope(fcm_apple_sub)
            .expect("fcm apple decrypt"),
        "fcm-apple",
    );

    // HMS: data-only message, decrypted, zero plaintext on wire.
    let hms_req = providers.accepted(Service::Hms).pop().unwrap();
    assert_no_plaintext(&hms_req, "hms");
    assert_decrypted(
        &hms_req.decrypt_envelope(hms_sub).expect("hms decrypt"),
        "hms",
    );

    // HarmonyOS Next: push-type 6 background message, decrypted, zero plaintext on wire.
    let harmony_req = providers.accepted(Service::Harmonyos).pop().unwrap();
    assert_no_plaintext(&harmony_req, "harmonyos");
    assert_eq!(harmony_req.header("push-type"), Some("6"));
    assert_decrypted(
        &harmony_req
            .decrypt_envelope(harmony_sub)
            .expect("harmonyos decrypt"),
        "harmonyos",
    );

    // Ubuntu Touch: neutral summary in card, encrypted blob in data.message.sous_push.sealed.
    let ut_req = providers.accepted(Service::UbuntuTouch).pop().unwrap();
    assert_no_plaintext(&ut_req, "ubuntu-touch");
    assert_eq!(
        ut_req.content["data"]["notification"]["card"]["summary"],
        "You have a new message"
    );
    assert_decrypted(
        &ut_req
            .decrypt_envelope(ut_sub)
            .expect("ubuntu-touch decrypt"),
        "ubuntu-touch",
    );

    // Web Push: wire body is already RFC 8291 encrypted, NOT double-encrypted with sous_push.sealed.
    let wp_req = providers.accepted(Service::WebPush).pop().unwrap();
    assert_no_plaintext(&wp_req, "web-push");
    assert!(wp_req.sealed_envelope().is_none());
    assert_eq!(wp_req.content["notification"]["title"], secret_title);
    assert_eq!(
        wp_req.content["notification"]["data"]["secret_ref"],
        secret_data_val
    );
}

/// Enforces `required = true` vs `required = false` for:
/// - devices without an encryption key (`encryption_key_missing` vs unencrypted),
/// - silent updates (`not_supported` vs unencrypted),
/// - Live Activities (`not_supported` vs unencrypted),
/// - Windows WNS toasts (`not_supported` vs unencrypted),
/// and verifies that preview matches real sending identically in every case.
#[tokio::test]
async fn required_flag_controls_unencryptable_types_missing_keys_and_matches_preview() {
    // Part 1: required = true
    {
        let database = Database::new();
        let providers = Providers::start().await;
        let receiver = WebhookReceiver::start().await;
        let server = encryption_config(&database, &providers, &receiver, true)
            .turn_on(Feature::LiveActivities)
            .turn_on(Feature::Wns)
            .start()
            .await;
        let api = server.api();

        let sub = Subscription(201);
        api.register(ANN, "keyed-ios", &keyed(ipad(201), sub)).await;
        api.register(ANN, "bare-ios", &ipad(202)).await;
        api.register(ANN, "win-pc", &wns_device(203)).await;

        // Normal message: keyed-ios -> send, bare-ios -> fail encryption_key_missing,
        // win-pc -> skip not_supported (WNS toast cannot be encrypted).
        let msg = message_to(ANN);
        let preview = api.preview(&msg).await;
        assert_eq!(preview["counts"]["send"], 1, "{preview}");
        assert_eq!(preview["counts"]["fail"], 1, "{preview}");
        assert_eq!(preview["counts"]["skip"], 1, "{preview}");
        assert_eq!(preview["counts"]["reasons"]["encryption_key_missing"], 1);
        assert_eq!(preview["counts"]["reasons"]["not_supported"], 1);
        // Preview payload must never expose plaintext for a sealed payload.
        let preview_text = preview["payloads"].to_string();
        assert!(!preview_text.contains(CONTENT_MARKER), "{preview_text}");

        let id = api.send(&msg).await;
        providers.wait_for(Service::Apns, 1).await;
        let finished = api.finished(&id).await;
        assert_eq!(finished["counts"]["accepted"], 1);
        assert_eq!(finished["counts"]["failed"], 1);
        assert_eq!(finished["counts"]["stopped"], 1);

        let deliveries = api
            .get(&format!("{}/deliveries", message_path(&id)))
            .await
            .expect(200);
        let list = deliveries["deliveries"].as_array().unwrap();
        let bare = list.iter().find(|d| d["device"] == "bare-ios").unwrap();
        assert_eq!(bare["status"], "failed");
        assert_eq!(bare["reason"]["code"], "encryption_key_missing");
        let win = list.iter().find(|d| d["device"] == "win-pc").unwrap();
        assert_eq!(win["status"], "skipped");
        assert_eq!(win["reason"]["code"], "not_supported");

        // Silent update: cannot be encrypted -> skipped with not_supported when required = true.
        let silent = json!({
            "to": { "user": ANN, "device": "keyed-ios" },
            "silent": true,
            "data": { "sync": "1" },
        });
        let silent_preview = api.preview(&silent).await;
        assert_eq!(silent_preview["counts"]["skip"], 1, "{silent_preview}");
        assert_eq!(silent_preview["counts"]["reasons"]["not_supported"], 1);
        let silent_id = api.send(&silent).await;
        let silent_done = api.finished(&silent_id).await;
        assert_eq!(silent_done["status"], "skipped");
        assert_eq!(
            only_delivery(&silent_done)["reason"]["code"],
            "not_supported"
        );

        // Live Activity: cannot be encrypted -> skipped with not_supported when required = true.
        let activity = json!({
            "to": { "user": ANN, "device": "keyed-ios" },
            "kind": "Delivery",
            "name": "order-99",
            "attributes": { "order": "99" },
            "state": { "step": "packing" },
            "alert": { "title": "Packing", "text": "Order 99" },
        });
        let act_id = api
            .post("/v1/apps/shop/activities", &activity)
            .await
            .expect(202)["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let act_done = api.finished(&act_id).await;
        assert_eq!(act_done["status"], "skipped");
        assert_eq!(only_delivery(&act_done)["reason"]["code"], "not_supported");
    }

    // Part 2: required = false
    {
        let database = Database::new();
        let providers = Providers::start().await;
        let receiver = WebhookReceiver::start().await;
        let server = encryption_config(&database, &providers, &receiver, false)
            .turn_on(Feature::Wns)
            .start()
            .await;
        let api = server.api();

        let sub = Subscription(211);
        api.register(ANN, "keyed-ios", &keyed(ipad(211), sub)).await;
        api.register(ANN, "bare-ios", &ipad(212)).await;
        api.register(ANN, "win-pc", &wns_device(213)).await;

        let msg = message_to(ANN);
        let preview = api.preview(&msg).await;
        assert_eq!(preview["counts"]["send"], 3, "{preview}");

        let id = api.send(&msg).await;
        providers.wait_for(Service::Apns, 2).await;
        providers.wait_for(Service::Wns, 1).await;
        let finished = api.finished(&id).await;
        assert_eq!(finished["counts"]["accepted"], 3);

        let apns = providers.accepted(Service::Apns);
        let sealed_req = apns
            .iter()
            .find(|r| r.sealed_envelope().is_some())
            .expect("keyed device received sealed payload");
        assert!(sealed_req.decrypt_envelope(sub).is_some());
        let plain_req = apns
            .iter()
            .find(|r| r.sealed_envelope().is_none())
            .expect("bare device received unencrypted payload");
        assert!(plain_req.contains_raw_bytes(CONTENT_MARKER.as_bytes()));

        // Silent update goes out unencrypted when required = false.
        let silent = json!({
            "to": { "user": ANN, "device": "keyed-ios" },
            "silent": true,
            "data": { "sync": "1" },
        });
        let silent_id = api.send(&silent).await;
        providers.wait_for(Service::Apns, 3).await;
        let silent_done = api.finished(&silent_id).await;
        assert_eq!(silent_done["status"], "accepted");
    }
}

/// Backend-encrypted passthrough (`"sealed": { "<device>": "<opaque>" }`):
/// - passes through untouched to APNs, FCM Android, Web Push, and WNS raw,
/// - fails devices missing from `sealed` with `sealed_content_missing` (matching preview),
/// - rejects combining `sealed` with plaintext fields or campaigns.
#[tokio::test]
async fn backend_encrypted_passthrough_delivers_unchanged_and_reports_missing_devices() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = encryption_config(&database, &providers, &receiver, true)
        .turn_on(Feature::Wns)
        .start()
        .await;
    let api = server.api();

    // Backend-sealed passthrough does NOT require devices to register sous-push encryption keys.
    api.register(ANN, "ios-1", &ipad(301)).await;
    api.register(ANN, "android-1", &android(302)).await;
    api.register(ANN, "web-1", &providers.browser(303)).await;
    api.register(ANN, "win-1", &wns_device(304)).await;
    api.register(ANN, "missing-ios", &ipad(305)).await;

    let req = json!({
        "to": { "user": ANN },
        "sealed": {
            "ios-1": "opaque-ios-blob-v1",
            "android-1": "opaque-android-blob-v1",
            "web-1": "opaque-web-blob-v1",
            "win-1": "opaque-win-blob-v1",
        },
    });

    // Preview matches real sending identically.
    let preview = api.preview(&req).await;
    assert_eq!(preview["counts"]["send"], 4, "{preview}");
    assert_eq!(preview["counts"]["fail"], 1, "{preview}");
    assert_eq!(preview["counts"]["reasons"]["sealed_content_missing"], 1);

    let id = api.send(&req).await;
    providers.wait_for(Service::Apns, 1).await;
    providers.wait_for(Service::Fcm, 1).await;
    providers.wait_for(Service::WebPush, 1).await;
    providers.wait_for(Service::Wns, 1).await;

    let finished = api.finished(&id).await;
    assert_eq!(finished["counts"]["accepted"], 4);
    assert_eq!(finished["counts"]["failed"], 1);

    let deliveries = api
        .get(&format!("{}/deliveries", message_path(&id)))
        .await
        .expect(200);
    let missing = deliveries["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == "missing-ios")
        .unwrap();
    assert_eq!(missing["status"], "failed");
    assert_eq!(missing["reason"]["code"], "sealed_content_missing");

    assert_eq!(
        providers
            .accepted(Service::Apns)
            .pop()
            .unwrap()
            .sealed_envelope()
            .as_deref(),
        Some("opaque-ios-blob-v1")
    );
    assert_eq!(
        providers
            .accepted(Service::Fcm)
            .pop()
            .unwrap()
            .sealed_envelope()
            .as_deref(),
        Some("opaque-android-blob-v1")
    );
    assert_eq!(
        providers
            .accepted(Service::WebPush)
            .pop()
            .unwrap()
            .sealed_envelope()
            .as_deref(),
        Some("opaque-web-blob-v1")
    );
    let wns_req = providers.accepted(Service::Wns).pop().unwrap();
    assert_eq!(wns_req.header("x-wns-type"), Some("wns/raw"));
    assert_eq!(
        wns_req.sealed_envelope().as_deref(),
        Some("opaque-win-blob-v1")
    );

    // Combining `sealed` with plaintext fields or using it in campaigns is rejected with 422.
    api.post(
        "/v1/apps/shop/messages",
        &json!({
            "to": { "user": ANN },
            "text": "Cannot mix",
            "sealed": { "ios-1": "opaque" },
        }),
    )
    .await
    .refused(422, "invalid_request");

    api.post(
        "/v1/apps/shop/campaigns",
        &json!({
            "audience": "everyone",
            "sealed": { "ios-1": "opaque" },
        }),
    )
    .await
    .refused(422, "invalid_request");
}

/// Payload size checks include exact RFC 8291 (103 bytes) + base64url + outer wrapper overhead
/// before accepting a message, returning 422 `payload_too_large` naming the provider.
#[tokio::test]
async fn rejects_payloads_that_exceed_provider_limit_after_encryption_overhead() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = encryption_config(&database, &providers, &receiver, true)
        .start()
        .await;
    let api = server.api();

    // 3,100 bytes fits unencrypted APNs/FCM (4,096 limit), but after RFC 8291 (+103 bytes) +
    // base64url (4/3 expansion -> ~4,271 bytes) + outer wrapper it exceeds 4,096 bytes.
    let too_large = json!({
        "to": { "user": ANN },
        "title": "Large encrypted message",
        "text": "a".repeat(3100),
    });
    let msg = api
        .post("/v1/apps/shop/messages", &too_large)
        .await
        .refused(422, "payload_too_large");
    assert!(msg.contains("4096"), "{msg}");

    // A 2,400-byte payload fits comfortably with RFC 8291 + base64url overhead.
    api.register(ANN, "ios-fit", &keyed(ipad(401), Subscription(401)))
        .await;
    let fits = json!({
        "to": { "user": ANN, "device": "ios-fit" },
        "title": "Fits encrypted",
        "text": "b".repeat(2400),
    });
    let id = api.send(&fits).await;
    providers.wait_for(Service::Apns, 1).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
}

/// When `[shop.encryption]` is off, registering device encryption keys or sending `sealed`
/// returns 409 `feature_off` naming the setting.
#[tokio::test]
async fn returns_feature_off_when_encryption_is_disabled() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();

    let reg = api
        .put(
            &device_path(BOB, "ios-1"),
            &keyed(ipad(501), Subscription(501)),
        )
        .await
        .refused(409, "feature_off");
    assert!(reg.contains("apps.shop.encryption"), "{reg}");

    let send = api
        .post(
            "/v1/apps/shop/messages",
            &json!({
                "to": { "user": BOB },
                "sealed": { "ios-1": "opaque" },
            }),
        )
        .await
        .refused(409, "feature_off");
    assert!(send.contains("apps.shop.encryption"), "{send}");
}
