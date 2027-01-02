//! End-to-end tests for `templates` (Phase 3A).

use serde_json::{Value, json};

use crate::{
    sim::behaviour::Service,
    support::{
        ANN, BOB, CONTENT_MARKER, Database, Feature, Providers, ServerConfig, WebhookReceiver,
        android, ipad, iphone, text, with,
    },
};

const TEMPLATES_PATH: &str = "/v1/apps/shop/templates";

fn order_template() -> Value {
    json!({
        "languages": {
            "en": {
                "title": format!("Order {{{{ order_id }}}} {CONTENT_MARKER}"),
                "subtitle": "From {{ shop }}",
                "text": "Total {{ amount }} CHF"
            },
            "de": {
                "title": format!("Bestellung {{{{ order_id }}}} {CONTENT_MARKER}"),
                "text": "Summe {{ amount }} CHF bei {{ shop }}"
            }
        }
    })
}

#[tokio::test]
async fn templates_feature_off_returns_409_with_setting_name() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();

    let message_with_template = json!({
        "to": { "user": ANN },
        "template": { "name": "order", "variables": {} }
    });
    let campaign_with_template = json!({
        "audience": "everyone",
        "template": { "name": "order", "variables": {} }
    });

    for (answer, label) in [
        (api.get(TEMPLATES_PATH).await, "GET /templates"),
        (
            api.put(&format!("{TEMPLATES_PATH}/order"), &order_template())
                .await,
            "PUT /templates/order",
        ),
        (
            api.get(&format!("{TEMPLATES_PATH}/order")).await,
            "GET /templates/order",
        ),
        (
            api.delete(&format!("{TEMPLATES_PATH}/order")).await,
            "DELETE /templates/order",
        ),
        (
            api.post(
                &format!("{TEMPLATES_PATH}/order/preview"),
                &json!({ "language": "en", "variables": {} }),
            )
            .await,
            "POST /templates/order/preview",
        ),
        (
            api.post("/v1/apps/shop/messages", &message_with_template)
                .await,
            "POST /messages",
        ),
        (
            api.post("/v1/apps/shop/messages/preview", &message_with_template)
                .await,
            "POST /messages/preview",
        ),
        (
            api.post("/v1/apps/shop/campaigns", &campaign_with_template)
                .await,
            "POST /campaigns",
        ),
        (
            api.post("/v1/apps/shop/campaigns/preview", &campaign_with_template)
                .await,
            "POST /campaigns/preview",
        ),
    ] {
        let message = answer.refused(409, "feature_off");
        assert!(
            message.contains("apps.shop.templates"),
            "{label}: {message}"
        );
    }
}

#[tokio::test]
async fn renders_multilingual_templates_with_language_fallback_and_preview() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Templates)
        .start()
        .await;
    let api = server.api();

    // Create template -> version 1, sorted variables.
    let created = api
        .put(&format!("{TEMPLATES_PATH}/order"), &order_template())
        .await
        .expect(200);
    assert_eq!(created["name"], "order");
    assert_eq!(created["version"], 1);
    assert_eq!(created["variables"], json!(["amount", "order_id", "shop"]));

    // Template preview verifies subtag fallback (de-CH -> de) and literal braces safety.
    let previewed = api
        .post(
            &format!("{TEMPLATES_PATH}/order/preview"),
            &json!({
                "language": "de-CH",
                "variables": { "order_id": "{{ shop }}", "amount": 19.95, "shop": "Kitchen" }
            }),
        )
        .await
        .expect(200);
    assert_eq!(previewed["language"], "de");
    assert_eq!(
        previewed["title"],
        format!("Bestellung {{{{ shop }}}} {CONTENT_MARKER}")
    );
    assert_eq!(previewed["text"], "Summe 19.95 CHF bei Kitchen");

    // Missing variable rejected with 422 missing_variable before sending.
    let missing = api
        .post(
            "/v1/apps/shop/messages",
            &json!({
                "to": { "user": ANN },
                "template": { "name": "order", "variables": { "order_id": "7" } }
            }),
        )
        .await;
    missing.refused(422, "missing_variable");

    // Register devices with different languages:
    // - ANN has de-CH iPhone (matches `de` via primary subtag)
    // - BOB has fr Android (falls back to `en`) and no-language iPad (falls back to `en`)
    api.register(ANN, "iphone", &iphone(1)).await;
    api.register(
        BOB,
        "android",
        &with(android(2), json!({ "language": "fr" })),
    )
    .await;
    api.register(BOB, "ipad", &ipad(3)).await;

    let msg = json!({
        "to": { "users": [ANN, BOB] },
        "template": {
            "name": "order",
            "variables": { "order_id": "1042", "amount": 42, "shop": "Kitchen" }
        }
    });

    // Preview matches real sending: 3 devices, 2 APNs payloads (de & en) + 1 FCM payload (en).
    let preview = api.preview(&msg).await;
    assert_eq!(preview["counts"]["send"], 3);
    assert_eq!(preview["payloads"].as_array().unwrap().len(), 3);

    // Send real message and inspect exact simulator payloads.
    let id = api.send(&msg).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(finished["accepted"], 3);

    let apns = providers.accepted(Service::Apns);
    assert_eq!(apns.len(), 2);
    let de_push = apns
        .iter()
        .find(|req| {
            req.content["aps"]["alert"]["title"]
                .as_str()
                .unwrap()
                .starts_with("Bestellung")
        })
        .expect("de-CH device must receive German text");
    assert_eq!(
        de_push.content["aps"]["alert"]["body"],
        "Summe 42 CHF bei Kitchen"
    );
    let en_push = apns
        .iter()
        .find(|req| {
            req.content["aps"]["alert"]["title"]
                .as_str()
                .unwrap()
                .starts_with("Order")
        })
        .expect("device without language must fall back to English");
    assert_eq!(en_push.content["aps"]["alert"]["subtitle"], "From Kitchen");
    assert_eq!(en_push.content["aps"]["alert"]["body"], "Total 42 CHF");

    let fcm = providers.accepted(Service::Fcm);
    assert_eq!(fcm.len(), 1);
    assert_eq!(
        fcm[0].content["message"]["notification"]["title"],
        format!("Order 1042 {CONTENT_MARKER}")
    );
    assert_eq!(
        fcm[0].content["message"]["notification"]["body"],
        "From Kitchen\nTotal 42 CHF"
    );

    // Longest rendered language enforces payload size check before accepting.
    let long_template = json!({
        "languages": {
            "en": { "title": "Short" },
            "de": { "title": "Lang", "text": "x".repeat(3900) }
        }
    });
    api.put(&format!("{TEMPLATES_PATH}/big"), &long_template)
        .await
        .expect(200);
    let too_big = api
        .post(
            "/v1/apps/shop/messages",
            &json!({
                "to": { "user": ANN },
                "template": { "name": "big", "variables": {} },
                "data": { "pad": "y".repeat(300) }
            }),
        )
        .await;
    let err_msg = too_big.refused(422, "payload_too_large");
    assert!(err_msg.contains("bytes"), "{err_msg}");

    // Update template bumps version and delete cleans up.
    let updated = api
        .put(&format!("{TEMPLATES_PATH}/order"), &order_template())
        .await
        .expect(200);
    assert_eq!(updated["version"], 2);
    assert_eq!(
        text(&api.get(TEMPLATES_PATH).await.expect(200)["templates"][0]["name"]),
        "big"
    );
    api.delete(&format!("{TEMPLATES_PATH}/order"))
        .await
        .expect(204);
    api.get(&format!("{TEMPLATES_PATH}/order"))
        .await
        .refused(404, "not_found");
}
