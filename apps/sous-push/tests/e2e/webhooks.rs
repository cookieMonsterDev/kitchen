//! What backends hear about their messages.

use std::time::Duration;

use serde_json::{Value, json};

use crate::{
    sim::behaviour::{Answer, Rule, Service},
    support::{
        ALL_EVENTS, ANN, BOB, CONTENT_MARKER, Database, Providers, Reply, Server, ServerConfig,
        WebhookReceiver, apns_token, eventually, ipad, list, message_to, start_server, text, time,
        unavailable, with,
    },
};

const EVENT_BATCHES: &str = "/v1/event-batches";

/// A server whose webhook gets these events.
async fn start_with(events: &[&str]) -> (Database, Providers, WebhookReceiver, Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.webhook("main", &receiver, events).start().await;
    (database, providers, receiver, server)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_message_is_an_event() {
    let (_database, _providers, receiver, server) = start_with(ALL_EVENTS).await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let to = json!({ "to": { "users": [ANN, BOB] } });
    let id = api.send(&with(message_to(ANN), to)).await;
    let event = receiver.event_of(&id, "message.accepted").await;

    assert_eq!(event["app"], "shop");
    assert_eq!(event["recipients"], 2);
    assert_eq!(
        (&event["accepted"], &event["failed"]),
        (&json!(1), &json!(1))
    );
    assert_eq!(event["stopped"], 0);
    assert_eq!(event["more_problems"], 0);
    let problem = &list(&event["problems"])[0];
    assert_eq!(problem["user"], BOB);
    assert_eq!(problem["device"], Value::Null);
    assert_eq!(
        (&problem["status"], &problem["reason"]),
        (&json!("failed"), &json!("no_device"))
    );

    let batches = receiver.batches();
    let content: Value = serde_json::from_str(&batches[0].body).unwrap();
    time(&content["timestamp"]);
    time(&batches[0].events[0]["timestamp"]);
    assert!(!batches[0].body.contains(CONTENT_MARKER));
}

/// The event lists what ended last, and counts what ended before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_problem_of_a_message_that_ends_in_parts_is_hidden() {
    let (_database, providers, receiver, server) = start_with(ALL_EVENTS).await;
    let api = server.api();
    for (number, user) in (1..).zip([ANN, BOB]) {
        api.register(user, "phone", &ipad(number)).await;
    }
    let refused = Answer::new(400).json(&json!({ "reason": "BadDeviceToken" }));
    providers.follow([
        Rule::answer(Service::Apns, unavailable())
            .device(apns_token(2))
            .times(1),
        Rule::answer(Service::Apns, refused),
    ]);

    let to = json!({ "to": { "users": [ANN, BOB] } });
    let id = api.send(&with(message_to(ANN), to)).await;
    let message = api.has_status(&id, "waiting").await;
    assert_eq!(message["failed"], 1);
    let event = receiver.event_of(&id, "message.failed").await;

    assert_eq!(event["failed"], 2);
    let problems = list(&event["problems"]);
    assert!(problems.iter().any(|problem| problem["user"] == BOB));
    let named = problems.len() as u64;
    assert_eq!(event["more_problems"], 2 - named);
    let message = api.message(&id).await;
    assert_eq!(list(&message["deliveries"]).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_ends_are_few_requests() {
    const MESSAGES: usize = 1000;
    let (_database, _providers, receiver, server) = start_with(ALL_EVENTS).await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let batch = json!({ "messages": vec![message_to(ANN); MESSAGES] });
    let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
    accepted.expect(202);
    eventually("all events", async || {
        let events = receiver.events("message.accepted");
        (events.len() == MESSAGES).then_some(())
    })
    .await;

    let batches = receiver.batches();
    assert!(batches.len() <= MESSAGES / 10, "{} requests", batches.len());
    assert!(batches.iter().all(|batch| batch.events.len() <= 500));
}

/// A caller finds the event in its own trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sampled_trace_comes_back() {
    let (_database, _providers, receiver, server) = start_with(ALL_EVENTS).await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let traceparent = format!("00-{trace_id}-00f067aa0ba902b7-01");
    let body = message_to(ANN).to_string();
    let headers = [("traceparent", traceparent.as_str())];
    let path = "/v1/apps/shop/messages";
    let accepted = api
        .call(reqwest::Method::POST, path, &headers, Some(body))
        .await;
    let accepted = accepted.expect(202);

    let event = receiver
        .event_of(text(&accepted["id"]), "message.accepted")
        .await;
    assert!(text(&event["traceparent"]).contains(trace_id), "{event}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_wait_is_told_once() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|shop| shop.set("apns", "retry_after", 60))
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    providers.follow([Rule::answer(Service::Apns, unavailable())]);

    let id = api.send(&message_to(ANN)).await;
    let event = receiver.event_of(&id, "message.delayed").await;

    assert_eq!(
        (&event["user"], &event["device"]),
        (&json!(ANN), &json!("phone"))
    );
    assert_eq!(event["reason"], "provider_unavailable");
    let message = api.message(&id).await;
    let wait = &message["deliveries"][0]["story"][1];
    assert_eq!(event["until"], wait["until"]);
    assert_eq!(receiver.events("message.delayed").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_that_was_not_taken_comes_again_unchanged() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    receiver.reply_with(Reply::status(500));

    let id = api.send(&message_to(ANN)).await;
    receiver.event_of(&id, "message.failed").await;

    receiver.reply_with(Reply::status(204));
    // The receiver itself checks that the ID and the body are the same.
    assert_eq!(receiver.tries(2).await.len(), 2);
    assert_eq!(receiver.events("message.failed").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_or_moved_receiver_did_not_take_it() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    receiver.reply_with(Reply::redirect("http://127.0.0.1:1/other"));

    let id = api.send(&message_to(ANN)).await;
    receiver.event_of(&id, "message.failed").await;
    receiver.reply_with(Reply::accept_after(Duration::from_secs(1)));
    receiver.tries(2).await;

    // Sending goes on while a webhook is slow.
    api.register(ANN, "phone", &ipad(1)).await;
    receiver.reply_with(Reply::accept_after(Duration::from_secs(10)));
    assert_eq!(api.deliver(&message_to(ANN)).await["status"], "accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_batches_can_be_seen_and_sent_now() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    receiver.gate.close();
    api.send(&message_to(ANN)).await;

    let batch = eventually("a waiting batch", async || {
        let page = api.get(&format!("{EVENT_BATCHES}?status=waiting")).await;
        list(&page.expect(200)["event_batches"]).first().cloned()
    })
    .await;
    assert_eq!(batch["webhook"], "main");
    assert_eq!(batch["status"], "waiting");
    assert!(
        !batch.to_string().contains(ANN),
        "a list is no place for users"
    );

    receiver.gate.open();
    let path = format!("{EVENT_BATCHES}/{}/redeliver", text(&batch["id"]));
    let answer = api.post(&path, &json!({})).await;
    assert!([200, 202, 204].contains(&answer.status), "{answer:?}");
    receiver.event("message.failed", |_| true).await;
    eventually("an empty list", async || {
        let page = api.get(EVENT_BATCHES).await.expect(200);
        list(&page["event_batches"]).is_empty().then_some(())
    })
    .await;
    let unknown = format!("{EVENT_BATCHES}/unknown/redeliver");
    api.post(&unknown, &json!({}))
        .await
        .refused(404, "not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_app_has_its_own_webhook() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let other = WebhookReceiver::start_as("other").await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .app("news", providers.app().set("", "webhook", "other"))
        .app("quiet", providers.app())
        .webhook("other", &other, &["message.failed"])
        .api_key("news", &["news", "quiet"], &["messages:send"], "")
        .start()
        .await;

    let api = server.api_of("news");
    for app in ["quiet", "news"] {
        let path = format!("/v1/apps/{app}/messages");
        api.post(&path, &message_to(BOB)).await.expect(202);
    }
    let id = server.api().send(&message_to(ANN)).await;
    receiver.event_of(&id, "message.failed").await;
    other
        .event("message.failed", |data| data["app"] == "news")
        .await;

    assert_eq!(other.events("message.failed").len(), 1);
    assert_eq!(receiver.events("message.failed").len(), 1);
}

/// The key `shop` may not even know that there is the app `news`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_of_a_shared_webhook_need_a_key_with_all_its_apps() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let permissions = ["events:read", "events:write"];
    let server = ServerConfig::new(&database, &providers, &receiver)
        .app("news", providers.app().set("", "webhook", "main"))
        .api_key("news", &["news"], &["messages:send"], "")
        .api_key("shop", &["shop"], &permissions, "")
        .api_key("both", &["news", "shop"], &permissions, "")
        .start()
        .await;
    receiver.reply_with(Reply::status(500));
    let news = server.api_of("news");
    let sent = news.post("/v1/apps/news/messages", &message_to(ANN)).await;
    sent.expect(202);

    let batches = async |key: &str| {
        let page = server.api_of(key).get(EVENT_BATCHES).await;
        list(&page.expect(200)["event_batches"]).to_vec()
    };
    let batch = eventually("a batch", async || batches("both").await.first().cloned());
    let batch = batch.await;
    let path = format!("{EVENT_BATCHES}/{}/redeliver", text(&batch["id"]));
    let redeliver = async |key: &str| server.api_of(key).post(&path, &json!({})).await;
    redeliver("shop").await.refused(404, "not_found");
    assert_eq!(batches("shop").await, [json!(null); 0]);
    redeliver("both").await.expect(202);
}
