//! End-to-end tests for `message.fallback`: once, and only when the user did not get or open a message.

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use tokio::time::sleep;

use crate::{
    sim::behaviour::{Answer, Rule, Service},
    support::{
        ANN, Api, BOB, Database, Feature, Providers, Server, ServerConfig, WebhookReceiver, ipad,
        message_to, text, with,
    },
};

const EVENTS: &[&str] = &["message.fallback", "message.accepted", "message.failed"];

async fn start(database: &Database, providers: &Providers, receiver: &WebhookReceiver) -> Server {
    ServerConfig::new(database, providers, receiver)
        .webhook("main", receiver, EVENTS)
        .turn_on(Feature::Fallback)
        .turn_on(Feature::Tracking)
        .turn_on(Feature::OnlyWhenNeeded)
        .start()
        .await
}

fn with_fallback(user: &str) -> Value {
    with(message_to(user), json!({ "fallback_after": 60 }))
}

fn count(receiver: &WebhookReceiver, id: &str) -> usize {
    let events = receiver.events("message.fallback");
    events.iter().filter(|ev| ev["data"]["id"] == id).count()
}

/// Lets the time to open messages pass, which is at least a minute. Returns false when the database is out
/// of reach.
async fn pass_the_time(database: &Database) -> bool {
    let Some(mut connection) = database.connect().await else {
        return false;
    };
    let later = Timestamp::now() + SignedDuration::from_secs(10);
    let pass = format!(
        "UPDATE event_batches SET due_at = 1 WHERE lease IS NULL AND due_at > {}",
        later.as_millisecond()
    );
    let pass = sqlx::query(AssertSqlSafe(pass));
    pass.execute(&mut connection).await.unwrap();
    true
}

async fn open(api: &Api, providers: &Providers, id: &str) {
    let pushes = providers.accepted_of(id);
    let token = text(&pushes[0].content["sous_push"]["token"]);
    let events = json!({ "events": [{ "token": token, "event": "opened" }] });
    api.post("/v1/client/track", &events).await.expect(204);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tells_once_that_a_message_was_not_opened_also_after_a_restart() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = start(&database, &providers, &receiver).await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let silent = api.send(&with_fallback(ANN)).await;
    let opened = api.send(&with_fallback(ANN)).await;
    let soon = (Timestamp::now() + SignedDuration::from_secs(2)).to_string();
    let scheduled = with(with_fallback(ANN), json!({ "send_at": soon }));
    let scheduled = api.send(&scheduled).await;
    for id in [&silent, &opened, &scheduled] {
        assert_eq!(api.finished(id).await["status"], "accepted");
    }
    open(&server.api_with(""), &providers, &opened).await;
    // The time is not over yet.
    sleep(Duration::from_millis(1500)).await;
    assert!(receiver.events("message.fallback").is_empty());

    server.stop();
    if !pass_the_time(&database).await {
        return;
    }
    let server = start(&database, &providers, &receiver).await;
    for id in [&silent, &scheduled] {
        let event = receiver.event_of(id, "message.fallback").await;
        assert_eq!(event["user"], ANN);
        assert_eq!(event["reason"], "not_opened");
    }
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(count(&receiver, &silent), 1);
    assert_eq!(count(&receiver, &scheduled), 1);
    assert_eq!(count(&receiver, &opened), 0);
    drop(server);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tells_at_once_that_nothing_reached_the_user() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = start(&database, &providers, &receiver).await;
    let api = server.api();

    // Bob has no device.
    let id = api.send(&with_fallback(BOB)).await;
    let event = receiver.event_of(&id, "message.fallback").await;
    assert_eq!(event["user"], BOB);
    assert_eq!(event["reason"], "no_device");

    let refused = Answer::new(400).json(&json!({ "reason": "BadTopic" }));
    providers.follow([Rule::answer(Service::Apns, refused)]);
    api.register(ANN, "phone", &ipad(1)).await;
    let id = api
        .send(&with(with_fallback(ANN), json!({ "expires_in": 5 })))
        .await;
    let finished = api.finished(&id).await;
    assert_ne!(finished["status"], "accepted");
    let event = receiver.event_of(&id, "message.fallback").await;
    assert_ne!(event["reason"], "not_opened");
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(count(&receiver, &id), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_who_is_online_or_a_message_that_is_cancelled_needs_no_other_way() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = start(&database, &providers, &receiver).await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let status = format!("{}/status", crate::support::user_path(ANN));
    api.put(&status, &json!({ "online": true }))
        .await
        .expect(204);
    let online = with(with_fallback(ANN), json!({ "only_when_needed": true }));
    let online = api.send(&online).await;
    assert_eq!(api.finished(&online).await["status"], "skipped");

    let soon = (Timestamp::now() + SignedDuration::from_secs(60)).to_string();
    let cancelled = with(with_fallback(ANN), json!({ "send_at": soon }));
    let cancelled = api.send(&cancelled).await;
    api.cancel(&cancelled).await.expect(200);

    sleep(Duration::from_millis(1500)).await;
    assert!(receiver.events("message.fallback").is_empty());
    if let Some(mut connection) = database.connect().await {
        let left = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM event_batches");
        assert_eq!(left.fetch_one(&mut connection).await.unwrap(), 0);
    }
}
