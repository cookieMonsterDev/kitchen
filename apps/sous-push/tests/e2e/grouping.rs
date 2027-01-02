//! End-to-end tests for notification grouping (Phase 3E).

use serde_json::json;

use crate::{
    sim::behaviour::Service,
    support::{
        ALL_EVENTS, ANN, Database, Providers, ServerConfig, WebhookReceiver, eventually, ipad,
        message_to, only_delivery, with,
    },
};

#[tokio::test]
async fn grouping_sends_first_combines_within_window_and_renders_multilingual_count() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .shop(|app| {
            app.set("grouping", "window", 5).set(
                "grouping",
                "text",
                json!({
                    "en": "{{ count }} new messages",
                    "de": "{{ count }} neue Nachrichten"
                }),
            )
        })
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &with(ipad(1), json!({ "language": "de-CH" })))
        .await;

    let grouped = |text: &str| with(message_to(ANN), json!({ "text": text, "group": "chat-12" }));

    // Preview on fresh window predicts immediate send.
    let preview1 = api.preview(&grouped("Hello")).await;
    assert_eq!(preview1["counts"]["send"], 1);

    // 1st message sends immediately with its original text.
    let id1 = api.send(&grouped("Hello")).await;
    let msg1 = api.finished(&id1).await;
    assert_eq!(msg1["status"], "accepted");
    let apns = providers.wait_for(Service::Apns, 1).await;
    assert_eq!(apns[0].content["aps"]["alert"]["body"], "Hello");
    let collapse_id = apns[0].header("apns-collapse-id").unwrap().to_owned();

    // Preview during open window predicts `grouping` wait without mutating the counter.
    let preview2 = api.preview(&grouped("Second")).await;
    assert_eq!(preview2["counts"]["wait"], 1);
    assert_eq!(preview2["counts"]["reasons"]["grouping"], 1);

    // 2nd message enters the grouping window; 3rd message replaces 2nd as `combined`.
    let id2 = api.send(&grouped("Second")).await;
    eventually("m2 waits", async || {
        let msg = api.message(&id2).await;
        (msg["status"] == "sending").then_some(())
    })
    .await;

    let id3 = api.send(&grouped("Third")).await;
    let msg2 = api.finished(&id2).await;
    let d2 = only_delivery(&msg2);
    assert_eq!(d2["status"], "replaced");
    assert_eq!(d2["reason"]["code"], "combined");

    // When the 5-second window ends, 3rd message sends "3 neue Nachrichten" with the same
    // collapse ID so it replaces the first notification on the device.
    let msg3 = api.finished(&id3).await;
    assert_eq!(msg3["status"], "accepted");
    let apns = providers.wait_for(Service::Apns, 2).await;
    assert_eq!(
        apns[1].content["aps"]["alert"]["body"],
        "3 neue Nachrichten"
    );
    assert_eq!(
        apns[1].header("apns-collapse-id"),
        Some(collapse_id.as_str())
    );

    // Campaigns reject `group` with 422.
    api.post(
        "/v1/apps/shop/campaigns",
        &json!({ "audience": "everyone", "title": "Hi", "group": "chat-12" }),
    )
    .await
    .refused(422, "invalid_request");
}
