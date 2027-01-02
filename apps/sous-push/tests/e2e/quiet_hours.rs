//! End-to-end tests for quiet hours (Phase 3D).

use jiff::{Timestamp, tz::TimeZone};
use serde_json::json;

use crate::support::{
    ALL_EVENTS, ANN, BOB, Database, Providers, ServerConfig, WebhookReceiver, eventually, ipad,
    message_to, only_delivery, with,
};

/// Returns `(from, to)` covering the current UTC time so `now` is guaranteed inside quiet hours
/// regardless of when the test runs.
fn active_window_around_now() -> (String, String) {
    let now = TimeZone::UTC.to_datetime(Timestamp::now());
    let hour = now.hour();
    let from = (hour + 23) % 24;
    let to = (hour + 2) % 24;
    (format!("{from:02}:00"), format!("{to:02}:00"))
}

#[tokio::test]
async fn quiet_hours_postpones_non_urgent_and_lets_urgent_through() {
    let (from, to) = active_window_around_now();
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .shop(|app| {
            app.set("quiet_hours", "from", from)
                .set("quiet_hours", "to", to)
                .set("quiet_hours", "then", "postpone")
        })
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &with(ipad(1), json!({ "time_zone": "UTC" })))
        .await;

    // Preview predicts quiet_hours wait for normal urgency.
    let normal = message_to(ANN);
    let preview = api.preview(&normal).await;
    assert_eq!(preview["counts"]["wait"], 1);
    assert_eq!(preview["counts"]["reasons"]["quiet_hours"], 1);

    // Sending stores a quiet_hours wait (cancelling confirms it is waiting, not sent).
    let id = api.send(&normal).await;
    eventually("message waits for quiet_hours", async || {
        let msg = api.message(&id).await;
        (msg["status"] == "sending" || msg["status"] == "queued").then_some(())
    })
    .await;
    let cancelled = api.cancel(&id).await.expect(200);
    assert_eq!(cancelled["cancelled"], 1);

    // Urgent message skips quiet hours in both preview and real sending.
    let urgent = with(message_to(ANN), json!({ "urgency": "urgent" }));
    let preview = api.preview(&urgent).await;
    assert_eq!(preview["counts"]["send"], 1);
    let delivery = api.deliver(&urgent).await;
    assert_eq!(delivery["status"], "accepted");
}

#[tokio::test]
async fn quiet_hours_drop_and_campaign_postponed_batches_across_zones() {
    let (from, to) = active_window_around_now();
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .shop(|app| {
            app.set("quiet_hours", "from", from)
                .set("quiet_hours", "to", to)
                .set("quiet_hours", "then", "drop")
        })
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &with(ipad(1), json!({ "time_zone": "UTC" })))
        .await;
    // Register BOB in a zone 12 hours away (daytime while UTC is in its 3-hour quiet window).
    api.register(
        BOB,
        "phone",
        &with(ipad(2), json!({ "time_zone": "Pacific/Auckland" })),
    )
    .await;

    // Preview and sending both drop ANN with `quiet_hours_dropped`.
    let msg = message_to(ANN);
    let preview = api.preview(&msg).await;
    assert_eq!(preview["counts"]["skip"], 1);
    assert_eq!(preview["counts"]["reasons"]["quiet_hours_dropped"], 1);

    let delivery = api.deliver(&msg).await;
    assert_eq!(delivery["status"], "skipped");
    assert_eq!(delivery["reason"]["code"], "quiet_hours_dropped");

    // BOB (in a daytime zone) still receives the message.
    let bob_delivery = api.deliver(&message_to(BOB)).await;
    assert_eq!(bob_delivery["status"], "accepted");

    // Campaign preview and execution agree: 1 sent (BOB), 1 dropped (ANN).
    let campaign = json!({
        "audience": "everyone",
        "title": "Quiet check",
        "text": "Hello",
    });
    let camp_preview = api
        .post("/v1/apps/shop/campaigns/preview", &campaign)
        .await
        .expect(200);
    assert_eq!(camp_preview["counts"]["send"], 1);
    assert_eq!(camp_preview["counts"]["skip"], 1);
    assert_eq!(camp_preview["counts"]["reasons"]["quiet_hours_dropped"], 1);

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
    assert_eq!(finished["counts"]["accepted"], 1);
    assert_eq!(finished["counts"]["stopped"], 1);
    assert_eq!(finished["reasons"]["quiet_hours_dropped"], 1);
    let _ = only_delivery;
}
