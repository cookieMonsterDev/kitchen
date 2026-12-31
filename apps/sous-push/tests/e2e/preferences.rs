//! End-to-end tests for category preferences (Phase 3D).

use jiff::Timestamp;
use reqwest::Method;
use serde_json::json;

use crate::support::{
    ALL_EVENTS, ANN, Database, Providers, ServerConfig, WebhookReceiver, client_token, ipad,
    message_to, only_delivery, user_path, with,
};

#[tokio::test]
async fn preferences_skip_turned_off_categories_protect_required_and_apply_to_waiting_messages() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .shop(|app| {
            app.set("categories.orders", "name", "Orders")
                .set("categories.news", "name", "News")
                .set("categories.news", "default", "off")
                .set("categories.security", "name", "Security")
                .set("categories.security", "required", true)
        })
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let prefs_path = format!("{}/preferences", user_path(ANN));

    // Initial preferences reflect configured defaults.
    let initial = api.get(&prefs_path).await.expect(200);
    assert_eq!(initial["categories"]["orders"]["is_on"], true);
    assert_eq!(initial["categories"]["news"]["is_on"], false);
    assert_eq!(initial["categories"]["security"]["is_on"], true);
    assert_eq!(initial["categories"]["security"]["is_required"], true);

    // Default-off category (`news`) is skipped in both preview and sending.
    let news_msg = with(message_to(ANN), json!({ "category": "news" }));
    let preview = api.preview(&news_msg).await;
    assert_eq!(preview["counts"]["skip"], 1);
    assert_eq!(preview["counts"]["reasons"]["category_off"], 1);

    let delivery = api.deliver(&news_msg).await;
    assert_eq!(delivery["status"], "skipped");
    assert_eq!(delivery["reason"]["code"], "category_off");

    // Client token with `preferences` scope turns `news` on and `orders` off.
    let token = client_token(ANN, json!({ "can": ["preferences"] }));
    let client = server.api_with(&token);
    let patched = client
        .call(
            Method::PATCH,
            "/v1/client/preferences",
            &[],
            Some(json!({ "news": true, "orders": false }).to_string()),
        )
        .await
        .expect(200);
    assert_eq!(patched["categories"]["news"]["is_on"], true);
    assert_eq!(patched["categories"]["orders"]["is_on"], false);

    // Required category cannot be turned off (422).
    client
        .call(
            Method::PATCH,
            "/v1/client/preferences",
            &[],
            Some(json!({ "security": false }).to_string()),
        )
        .await
        .refused(422, "invalid_request");

    // Unknown category is rejected with 422 unknown_category.
    api.call(
        Method::PATCH,
        &prefs_path,
        &[],
        Some(json!({ "unknown": false }).to_string()),
    )
    .await
    .refused(422, "unknown_category");

    // Now `news` is delivered and `orders` is skipped.
    let news_delivery = api.deliver(&news_msg).await;
    assert_eq!(news_delivery["status"], "accepted");

    let orders_msg = with(message_to(ANN), json!({ "category": "orders" }));
    let orders_delivery = api.deliver(&orders_msg).await;
    assert_eq!(orders_delivery["status"], "skipped");
    assert_eq!(orders_delivery["reason"]["code"], "category_off");

    // Required category always sends.
    let sec_msg = with(message_to(ANN), json!({ "category": "security" }));
    let sec_delivery = api.deliver(&sec_msg).await;
    assert_eq!(sec_delivery["status"], "accepted");

    // A preference changed while a scheduled message is waiting takes effect when it wakes up.
    let send_at = Timestamp::from_millisecond(Timestamp::now().as_millisecond() + 3_000)
        .unwrap()
        .to_string();
    let scheduled_news = with(
        message_to(ANN),
        json!({ "category": "news", "send_at": send_at }),
    );
    let id = api.send(&scheduled_news).await;
    api.call(
        Method::PATCH,
        &prefs_path,
        &[],
        Some(json!({ "news": false }).to_string()),
    )
    .await
    .expect(200);
    let finished = api.finished(&id).await;
    let delivery = only_delivery(&finished);
    assert_eq!(delivery["status"], "skipped");
    assert_eq!(delivery["reason"]["code"], "category_off");
}
