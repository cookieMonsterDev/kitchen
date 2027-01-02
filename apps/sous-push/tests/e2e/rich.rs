//! End-to-end tests for rich and silent notifications (Phase 3B).

use serde_json::{Value, json};

use crate::{
    sim::behaviour::Service,
    support::{ANN, CONTENT_MARKER, android, ipad, list, on_apple_through_fcm, start_server, with},
};

#[tokio::test]
async fn maps_rich_fields_across_apns_fcm_and_web_push_matching_preview() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();

    api.register(ANN, "ios", &ipad(1)).await;
    api.register(ANN, "android", &android(2)).await;
    api.register(ANN, "ios-fcm", &on_apple_through_fcm(3)).await;
    api.register(ANN, "browser", &providers.browser(4)).await;

    let msg = json!({
        "to": { "user": ANN },
        "title": format!("Order ready {CONTENT_MARKER}"),
        "subtitle": "Pickup window",
        "text": "Your bag is waiting at counter 2.",
        "category": "orders",
        "link": "https://shop.example/orders/42",
        "image": "https://cdn.shop.example/orders/42.png",
        "actions": [
            { "id": "open", "title": "View order", "link": "https://shop.example/orders/42/view" },
            { "id": "snooze", "title": "Remind me later" }
        ],
        "sound": "chime.caf",
        "badge": 3,
        "data": { "order": "42" }
    });

    // Preview matches what each provider receives, including omitted fields on Web Push.
    let preview = api.preview(&msg).await;
    assert_eq!(preview["counts"]["send"], 4);
    let preview_payloads = list(&preview["payloads"]);
    let web_preview = preview_payloads
        .iter()
        .find(|payload| payload["provider"] == "web_push")
        .expect("web_push preview payload");
    assert_eq!(
        web_preview["body"]["notification"]["image"],
        "https://cdn.shop.example/orders/42.png"
    );
    assert_eq!(
        web_preview["body"]["notification"]["actions"],
        json!([
            { "action": "open", "title": "View order", "navigate": "https://shop.example/orders/42/view" },
            { "action": "snooze", "title": "Remind me later", "navigate": "https://shop.example/orders/42" }
        ])
    );
    assert!(web_preview["body"]["notification"].get("sound").is_none());
    assert!(web_preview["body"]["notification"].get("badge").is_none());

    // Send real message and verify exact captured requests in all 3 simulators.
    let id = api.send(&msg).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(finished["accepted"], 4);

    // APNs: mutable-content, badge, sound, category, sous_push.image & actions.
    let apns = providers.accepted(Service::Apns);
    assert_eq!(apns.len(), 1);
    assert_eq!(apns[0].header("apns-push-type"), Some("alert"));
    assert_eq!(apns[0].header("apns-priority"), Some("10"));
    assert_eq!(apns[0].content["aps"]["mutable-content"], 1);
    assert_eq!(apns[0].content["aps"]["sound"], "chime.caf");
    assert_eq!(apns[0].content["aps"]["badge"], 3);
    assert_eq!(apns[0].content["aps"]["category"], "orders");
    assert_eq!(
        apns[0].content["sous_push"]["image"],
        "https://cdn.shop.example/orders/42.png"
    );
    assert_eq!(
        apns[0].content["sous_push"]["actions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // FCM: both Android and iOS-through-FCM captured.
    let fcm = providers.accepted(Service::Fcm);
    assert_eq!(fcm.len(), 2);
    let fcm_android = fcm
        .iter()
        .find(|req| req.content["message"].get("android").is_some())
        .expect("Android FCM request");
    assert_eq!(
        fcm_android.content["message"]["notification"]["image"],
        "https://cdn.shop.example/orders/42.png"
    );
    assert_eq!(
        fcm_android.content["message"]["android"]["notification"]["sound"],
        "chime.caf"
    );
    assert_eq!(
        fcm_android.content["message"]["android"]["notification"]["notification_count"],
        3
    );
    let sous: Value = serde_json::from_str(
        fcm_android.content["message"]["data"]["sous_push"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sous["actions"][0]["id"], "open");
    assert_eq!(sous["actions"][1]["id"], "snooze");

    let fcm_ios = fcm
        .iter()
        .find(|req| req.content["message"].get("apns").is_some())
        .expect("iOS-via-FCM request");
    assert_eq!(
        fcm_ios.content["message"]["apns"]["fcm_options"]["image"],
        "https://cdn.shop.example/orders/42.png"
    );
    assert_eq!(
        fcm_ios.content["message"]["apns"]["payload"]["aps"]["mutable-content"],
        1
    );

    // Web Push: decrypted declarative notification has image & actions, no sound/badge.
    let web = providers.accepted(Service::WebPush);
    assert_eq!(web.len(), 1);
    assert_eq!(
        web[0].content["notification"]["image"],
        "https://cdn.shop.example/orders/42.png"
    );
    assert_eq!(
        web[0].content["notification"]["actions"],
        json!([
            { "action": "open", "title": "View order", "navigate": "https://shop.example/orders/42/view" },
            { "action": "snooze", "title": "Remind me later", "navigate": "https://shop.example/orders/42" }
        ])
    );
    assert!(web[0].content["notification"].get("sound").is_none());
    assert!(web[0].content["notification"].get("badge").is_none());
}

#[tokio::test]
async fn silent_updates_send_background_to_apns_data_to_fcm_and_skip_web_push() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();

    api.register(ANN, "ios", &ipad(10)).await;
    api.register(ANN, "android", &android(11)).await;
    api.register(ANN, "browser", &providers.browser(12)).await;

    let silent = json!({
        "to": { "user": ANN },
        "silent": true,
        "urgency": "urgent",
        "data": { "sync": "inbox" }
    });

    // Preview reports send for APNs & FCM, skip (not_supported) for Web Push.
    let preview = api.preview(&silent).await;
    assert_eq!(preview["counts"]["send"], 2);
    assert_eq!(preview["counts"]["skip"], 1);
    assert_eq!(preview["counts"]["reasons"]["not_supported"], 1);
    let browser_preview = list(&preview["devices"])
        .iter()
        .find(|device| device["device"] == "browser")
        .expect("browser in preview");
    assert_eq!(browser_preview["verdict"], "skip");
    assert_eq!(browser_preview["reason"]["code"], "not_supported");

    // Real send matches preview exactly.
    let id = api.send(&silent).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(finished["accepted"], 2);
    assert_eq!(finished["stopped"], 1);
    let browser_delivery = list(&finished["deliveries"])
        .iter()
        .find(|delivery| delivery["device"] == "browser")
        .expect("browser delivery");
    assert_eq!(browser_delivery["status"], "skipped");
    assert_eq!(browser_delivery["reason"]["code"], "not_supported");

    // APNs received background push with priority 5 and content-available: 1 (no alert/sound/badge).
    let apns = providers.accepted(Service::Apns);
    assert_eq!(apns.len(), 1);
    assert_eq!(apns[0].header("apns-push-type"), Some("background"));
    assert_eq!(apns[0].header("apns-priority"), Some("5"));
    assert_eq!(apns[0].content["aps"], json!({ "content-available": 1 }));
    assert_eq!(apns[0].content["sync"], "inbox");

    // FCM received data-only message with NORMAL priority and no notification blocks.
    let fcm = providers.accepted(Service::Fcm);
    assert_eq!(fcm.len(), 1);
    assert!(fcm[0].content["message"].get("notification").is_none());
    assert!(
        fcm[0].content["message"]["android"]
            .get("notification")
            .is_none()
    );
    assert_eq!(fcm[0].content["message"]["android"]["priority"], "NORMAL");
    assert_eq!(fcm[0].content["message"]["data"]["sync"], "inbox");

    // Zero requests sent to Web Push!
    assert!(providers.requests(Service::WebPush).is_empty());
}

#[tokio::test]
async fn validates_rich_and_silent_fields_on_messages_and_campaigns() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();

    let base = json!({ "to": { "user": ANN }, "title": "Hi" });
    for bad in [
        with(
            base.clone(),
            json!({ "image": "http://insecure.example/a.png" }),
        ),
        with(
            base.clone(),
            json!({
                "actions": [
                    { "id": "a", "title": "A" },
                    { "id": "b", "title": "B" },
                    { "id": "c", "title": "C" },
                    { "id": "d", "title": "D" }
                ]
            }),
        ),
        with(
            base.clone(),
            json!({
                "actions": [
                    { "id": "dup", "title": "A" },
                    { "id": "dup", "title": "B" }
                ]
            }),
        ),
        with(base.clone(), json!({ "silent": true })),
        json!({
            "to": { "user": ANN },
            "silent": true,
            "image": "https://cdn.shop.example/a.png"
        }),
    ] {
        api.post("/v1/apps/shop/messages", &bad)
            .await
            .refused(422, "invalid_request");
    }

    // Campaigns accept rich fields and preview them.
    api.register(ANN, "ios", &ipad(20)).await;
    let cmp_preview = api
        .post(
            "/v1/apps/shop/campaigns/preview",
            &json!({
                "audience": "everyone",
                "title": format!("Sale {CONTENT_MARKER}"),
                "image": "https://cdn.shop.example/sale.png",
                "badge": 1
            }),
        )
        .await
        .expect(200);
    assert_eq!(cmp_preview["counts"]["send"], 1);
    assert_eq!(
        cmp_preview["payloads"][0]["body"]["aps"]["mutable-content"],
        1
    );
    assert_eq!(cmp_preview["payloads"][0]["body"]["aps"]["badge"], 1);
}
