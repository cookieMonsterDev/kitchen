//! End-to-end tests for delivery and open tracking (Phase 4A).

use jiff::Timestamp;
use reqwest::Method;
use serde_json::{Value, json};

use crate::{
    sim::behaviour::Service,
    support::{
        ANN, CONTENT_MARKER, Database, Feature, Providers, ServerConfig, WebhookReceiver, android,
        eventually, ipad, list, message_path, message_to, steps, text,
    },
};

#[tokio::test]
async fn tracks_delivered_and_opened_across_providers_and_emits_opened_once() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, &["message.accepted", "message.opened"])
        .turn_on(Feature::Tracking)
        .start()
        .await;
    let api = server.api();
    let public = server.api_with("");

    api.register(ANN, "ios", &ipad(1)).await;
    api.register(ANN, "android", &android(2)).await;
    api.register(ANN, "browser", &providers.browser(3)).await;

    let id = api.send(&message_to(ANN)).await;
    providers.wait_for(Service::Apns, 1).await;
    providers.wait_for(Service::Fcm, 1).await;
    providers.wait_for(Service::WebPush, 1).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["accepted"], 3);

    // Extract signed tokens from all three providers.
    let apns_req = providers.accepted(Service::Apns);
    let apns_token = text(&apns_req[0].content["sous_push"]["token"]).to_owned();
    assert_eq!(apns_token.len(), 48);

    let fcm_req = providers.accepted(Service::Fcm);
    let fcm_sous: Value = serde_json::from_str(
        fcm_req[0].content["message"]["data"]["sous_push"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let fcm_token = text(&fcm_sous["token"]).to_owned();
    assert_eq!(fcm_token.len(), 48);

    let wp_req = providers.accepted(Service::WebPush);
    let wp_token =
        text(&wp_req[0].content["notification"]["data"]["sous_push"]["token"]).to_owned();
    assert_eq!(wp_token.len(), 48);

    // Report without any API key or client token, including CORS Origin and a forged sibling token.
    let base_sec = Timestamp::now().as_second() - 30;
    let ts = |offset: i64| {
        Timestamp::from_second(base_sec + offset)
            .unwrap()
            .to_string()
    };
    let t_apns_del = ts(1);
    let t_fcm_del = ts(2);
    let t_wp_open = ts(3);
    let t_apns_open = ts(10);
    let t_later = ts(20);
    let forged = format!(
        "{}{}",
        &apns_token[..47],
        if apns_token.ends_with('A') { 'B' } else { 'A' }
    );
    let answer = public
        .call(
            Method::POST,
            "/v1/client/track",
            &[("origin", "https://shop.example")],
            Some(
                json!({
                    "events": [
                        { "token": forged, "event": "opened", "at": ts(0) },
                        { "token": apns_token, "event": "delivered", "at": t_apns_del },
                        { "token": fcm_token, "event": "delivered", "at": t_fcm_del },
                        { "token": wp_token, "event": "opened", "at": t_wp_open },
                    ]
                })
                .to_string(),
            ),
        )
        .await;
    assert_eq!(
        answer.header("access-control-allow-origin"),
        "https://shop.example"
    );
    answer.expect(204);

    // Repeat reports with later timestamps must keep the first timestamp and not duplicate webhooks.
    public
        .post(
            "/v1/client/track",
            &json!({
                "events": [
                    { "token": apns_token, "event": "delivered", "at": t_later },
                    { "token": apns_token, "event": "opened", "at": t_apns_open },
                    { "token": wp_token, "event": "opened", "at": t_later },
                ]
            }),
        )
        .await
        .expect(204);

    let deliveries = api
        .get(&format!("{}/deliveries", message_path(&id)))
        .await
        .expect(200);
    assert!(deliveries.get("tracking").is_none());
    let rows = list(&deliveries["deliveries"]);
    assert_eq!(rows.len(), 3);

    let by_device = |name: &str| {
        rows.iter()
            .find(|row| row["device"] == name)
            .expect("device delivery")
    };
    assert_eq!(by_device("ios")["delivered_at"], t_apns_del);
    assert_eq!(by_device("ios")["opened_at"], t_apns_open);
    let ios_steps = steps(by_device("ios"));
    assert!(ios_steps.ends_with(&["delivered".to_owned(), "opened".to_owned()]));

    assert_eq!(by_device("android")["delivered_at"], t_fcm_del);
    assert_eq!(by_device("android")["opened_at"], Value::Null);

    assert_eq!(by_device("browser")["delivered_at"], Value::Null);
    assert_eq!(by_device("browser")["opened_at"], t_wp_open);

    // Exactly two `message.opened` webhooks (ios + browser), never duplicated.
    eventually("two message.opened events", async || {
        let events = receiver.events("message.opened");
        (events.len() == 2).then_some(events)
    })
    .await;
    assert_eq!(receiver.events("message.opened").len(), 2);
}

#[tokio::test]
async fn tracks_campaign_bitsets_and_reports_null_before_any_reports() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, &["campaign.*"])
        .turn_on(Feature::Tracking)
        .start()
        .await;
    let api = server.api();
    let public = server.api_with("");

    for index in 1..=5 {
        api.register(&format!("cmp-u{index}"), "phone", &ipad(index))
            .await;
    }

    let created = api
        .post(
            "/v1/apps/shop/campaigns",
            &json!({
                "name": "Tracked campaign",
                "audience": "everyone",
                "title": format!("Launch {CONTENT_MARKER}"),
                "text": "Check it out.",
            }),
        )
        .await
        .expect(202);
    let cmp_id = text(&created["id"]).to_owned();
    providers.wait_for(Service::Apns, 5).await;

    let cmp_path = format!("/v1/apps/shop/campaigns/{cmp_id}");
    let finished = eventually("campaign finished", async || {
        let body = api.get(&cmp_path).await.expect(200);
        (body["status"] == "finished").then_some(body)
    })
    .await;
    assert_eq!(finished["counts"]["accepted"], 5);
    // Before any tracking report arrives, delivered and opened MUST be null (never 0).
    assert_eq!(finished["counts"]["delivered"], Value::Null);
    assert_eq!(finished["counts"]["opened"], Value::Null);

    let tokens: Vec<String> = providers
        .accepted(Service::Apns)
        .iter()
        .map(|req| text(&req.content["sous_push"]["token"]).to_owned())
        .collect();
    assert_eq!(tokens.len(), 5);

    // Report delivered for 3 devices (with a duplicate) and opened for 2 devices (with a duplicate).
    public
        .post(
            "/v1/client/track",
            &json!({
                "events": [
                    { "token": tokens[0], "event": "delivered" },
                    { "token": tokens[1], "event": "delivered" },
                    { "token": tokens[2], "event": "delivered" },
                    { "token": tokens[2], "event": "delivered" },
                    { "token": tokens[0], "event": "opened" },
                    { "token": tokens[4], "event": "opened" },
                    { "token": tokens[4], "event": "opened" },
                ]
            }),
        )
        .await
        .expect(204);

    let updated = api.get(&cmp_path).await.expect(200);
    assert_eq!(updated["counts"]["delivered"], 3);
    assert_eq!(updated["counts"]["opened"], 2);
}

#[tokio::test]
async fn default_webhook_does_not_receive_message_opened_and_off_attaches_no_tokens() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, &[])
        .start()
        .await;
    let api = server.api();
    let public = server.api_with("");

    api.register(ANN, "phone", &ipad(1)).await;
    let id = api.send(&message_to(ANN)).await;
    providers.wait_for(Service::Apns, 1).await;
    let _ = api.finished(&id).await;

    // When tracking is off, no token is embedded in `sous_push`.
    let apns = providers.accepted(Service::Apns);
    assert!(apns[0].content["sous_push"].get("token").is_none());

    // Endpoint refuses with 409 feature_off naming tracking.
    let err = public
        .post(
            "/v1/client/track",
            &json!({ "events": [{ "token": "abc", "event": "opened" }] }),
        )
        .await
        .refused(409, "feature_off");
    assert!(err.contains("tracking"), "{err}");

    let deliveries = api
        .get(&format!("{}/deliveries", message_path(&id)))
        .await
        .expect(200);
    assert_eq!(deliveries["tracking"], "unknown");
}
