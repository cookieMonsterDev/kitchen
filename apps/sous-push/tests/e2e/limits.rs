//! End-to-end tests for frequency limits (Phase 3E).

use serde_json::json;

use crate::support::{
    ALL_EVENTS, ANN, BOB, Database, Providers, ServerConfig, WebhookReceiver, eventually, ipad,
    iphone, message_to, with,
};

#[tokio::test]
async fn frequency_limits_enforce_quota_allow_urgent_dedup_devices_and_keep_preview_read_only() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .shop(|app| {
            app.set("categories.news", "name", "News")
                .set("categories.orders", "name", "Orders")
                .set(
                    "",
                    "limits",
                    json!([
                        { "name": "news_hour", "category": "news", "messages": 2, "per": "hour" },
                        { "name": "all_hour", "messages": 5, "per": "hour" }
                    ]),
                )
        })
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(BOB, "d1", &ipad(2)).await;
    api.register(BOB, "d2", &iphone(3)).await;
    api.register(BOB, "d3", &ipad(4)).await;

    let news_ann = with(message_to(ANN), json!({ "category": "news" }));

    // Preview must never consume quota even when called repeatedly.
    for _ in 0..4 {
        let preview = api.preview(&news_ann).await;
        assert_eq!(preview["counts"]["send"], 1);
    }

    // First 2 messages are accepted; 3rd is skipped with `limit_reached`.
    assert_eq!(api.deliver(&news_ann).await["status"], "accepted");
    assert_eq!(api.deliver(&news_ann).await["status"], "accepted");

    let preview_over = api.preview(&news_ann).await;
    assert_eq!(preview_over["counts"]["skip"], 1);
    assert_eq!(preview_over["counts"]["reasons"]["limit_reached"], 1);

    let third = api.deliver(&news_ann).await;
    assert_eq!(third["status"], "skipped");
    assert_eq!(third["reason"]["code"], "limit_reached");

    // Urgent message bypasses frequency limits.
    let urgent = with(news_ann.clone(), json!({ "urgency": "urgent" }));
    assert_eq!(api.preview(&urgent).await["counts"]["send"], 1);
    assert_eq!(api.deliver(&urgent).await["status"], "accepted");

    // Other category (`orders`) is unaffected by `news_hour`.
    let orders = with(message_to(ANN), json!({ "category": "orders" }));
    assert_eq!(api.deliver(&orders).await["status"], "accepted");

    // Campaign to BOB (3 devices) counts ONCE toward `news_hour` (limit = 2).
    let campaign = json!({
        "audience": "everyone",
        "title": "Campaign",
        "text": "News update",
        "category": "news",
    });
    let created = api
        .post("/v1/apps/shop/campaigns", &campaign)
        .await
        .expect(202);
    let cid = created["id"].as_str().unwrap();
    let finished = eventually("campaign finishes", async || {
        let view = api
            .get(&format!("/v1/apps/shop/campaigns/{cid}"))
            .await
            .expect(200);
        (view["status"] == "finished").then_some(view)
    })
    .await;
    // BOB's 3 devices are accepted (counted once = 1/2); ANN's 1 device is skipped (limit_reached).
    assert_eq!(finished["counts"]["accepted"], 3);
    assert_eq!(finished["reasons"]["limit_reached"], 1);

    // BOB still has 1 remaining message in `news_hour` (2/2), then hits the limit on 3/2.
    let news_bob = with(message_to(BOB), json!({ "category": "news" }));
    let second_bob = api.send(&news_bob).await;
    assert_eq!(api.finished(&second_bob).await["status"], "accepted");

    let third_bob = api.send(&news_bob).await;
    let finished_third = api.finished(&third_bob).await;
    assert_eq!(finished_third["status"], "skipped");
    assert_eq!(finished_third["reason"]["code"], "limit_reached");
}
