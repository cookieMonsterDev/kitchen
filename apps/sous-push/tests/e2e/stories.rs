//! Each delay and each end has a reason.

use std::time::Duration;

use futures_util::future::join_all;
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    sim::behaviour::{Answer, Behaviour, Ending, Matching, Rule, Service},
    support::{
        ANN, Database, Providers, ServerConfig, WebhookReceiver, all_steps, android, ipad, list,
        message_to, only_delivery, start_server, text, time, unavailable, with,
    },
};

/// Checks that no time above a second passed without a reason, and that the end has one. The server
/// explains a delay when it notices it, so this holds on a slow machine too.
#[track_caller]
fn check(message: &Value, delivery: &Value) {
    let mut before = time(&message["created_at"]);
    let mut is_explained = false;
    for entry in list(&message["story"])
        .iter()
        .chain(list(&delivery["story"]))
    {
        let at = time(&entry["at"]);
        let gap = at.duration_since(before);
        assert!(
            gap.as_secs_f64() <= 1.0 || is_explained,
            "{gap:?}: {delivery}"
        );
        before = at;
        // The time after a request to a provider is that of its answer.
        let step = text(&entry["step"]);
        is_explained = ["waiting", "sent", "retried"].contains(&step);
        let needs_reason = !["queued", "sent", "retried", "accepted"].contains(&step);
        assert_eq!(!entry["reason"].is_null(), needs_reason, "{delivery}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliveries_with_all_kinds_of_trouble_have_complete_stories() {
    const MESSAGES: u32 = 300;
    /// Enough for three tries. With more, chance could stop a message until it expires.
    const TROUBLE: Duration = Duration::from_secs(40);
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    for number in 0..20 {
        let device = if number % 2 == 0 {
            ipad(number)
        } else {
            android(number)
        };
        api.register(&format!("{ANN}-{number}"), "phone", &device)
            .await;
    }
    let share = |service, share, ending| Rule {
        matching: Matching::ShareOfRequests(share),
        ..Rule::new(service, ending)
    };
    let goodbye = Ending::GoAway {
        text: "".into(),
        answer: None,
    };
    providers.behave(Behaviour {
        delay_ms: 1..=200,
        rules: vec![
            share(Service::Apns, 0.05, Ending::Answer(unavailable())),
            share(Service::Apns, 0.02, goodbye),
            share(Service::Apns, 0.02, Ending::Reset),
            share(Service::Fcm, 0.05, Ending::Answer(Answer::new(503))),
            share(Service::Fcm, 0.02, Ending::Close),
        ],
        ..Behaviour::default()
    });

    let ids = join_all((0..MESSAGES).map(async |number| {
        let message = message_to(&format!("{ANN}-{}", number % 20));
        api.send(&with(message, json!({ "expires_in": 120 }))).await
    }))
    .await;
    sleep(TROUBLE).await;
    providers.behave(Behaviour::default());
    let patience = Duration::from_secs(120);
    for id in &ids {
        let message = api.finished_within(patience, id).await;
        check(&message, &only_delivery(&message));
        assert_eq!(message["status"], "accepted", "{message}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_broke_is_explained() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &android(1)).await;
    providers.follow([Rule::new(Service::Fcm, Ending::Close)]);

    // It would expire before the next try.
    let message = with(message_to(ANN), json!({ "expires_in": 5 }));
    let delivery = api.deliver(&message).await;

    assert_eq!(delivery["status"], "failed");
    let reason = &delivery["reason"];
    assert_eq!(reason["code"], "no_answer");
    assert!(text(&reason["sentence"]).contains("the connection to it broke"));
    assert!(text(&reason["remedy"]).contains("may have taken the message"));
}

/// It is the server that is slow here, and the story has to say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_of_the_configuration_is_a_reason_to_wait() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        // One each second.
        .shop(|shop| shop.set("fcm", "messages_per_minute", 60))
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &android(1)).await;

    let batch = json!({ "messages": vec![message_to(ANN); 6] });
    let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
    let accepted = accepted.expect(202);
    let mut waits = 0;
    for message in list(&accepted["messages"]) {
        let message = api.finished(text(&message["id"])).await;
        let delivery = only_delivery(&message);
        check(&message, &delivery);
        waits += usize::from(all_steps(&delivery).contains(&"waiting speed_limit".to_owned()));
    }
    assert!(waits >= 3, "{waits}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_connections_are_a_reason_to_wait_but_not_for_urgent_messages() {
    let database = Database::new();
    let providers = Providers::start().await;
    providers.behave(Behaviour {
        delay_ms: 1000..=1000,
        streams: 4,
        ..Behaviour::default()
    });
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|shop| shop.set("apns", "max_connections", 1))
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let batch = json!({ "messages": vec![message_to(ANN); 24] });
    let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
    let accepted = accepted.expect(202);
    let urgent = with(message_to(ANN), json!({ "urgency": "urgent" }));
    let sent_at = Timestamp::now();
    let urgent = api.send(&urgent).await;
    api.finished(&urgent).await;
    let took = Timestamp::now().duration_since(sent_at).as_secs_f64();
    assert!(
        took < 4.0,
        "an urgent message waited for the others: {took}"
    );

    let mut waits = 0;
    for message in list(&accepted["messages"]) {
        let message = api.finished(text(&message["id"])).await;
        let delivery = only_delivery(&message);
        check(&message, &delivery);
        waits += usize::from(all_steps(&delivery).contains(&"waiting provider_busy".to_owned()));
    }
    assert!(waits >= 8, "{waits}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_expires_when_nothing_could_be_tried() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    providers.apns.close();

    let id = api
        .send(&with(message_to(ANN), json!({ "expires_in": 3 })))
        .await;
    let message = api.finished(&id).await;

    let delivery = only_delivery(&message);
    check(&message, &delivery);
    let last = list(&delivery["story"]).last().unwrap();
    let codes = ["expired", "provider_unreachable"];
    assert!(codes.contains(&text(&last["reason"]["code"])), "{delivery}");
    let status = text(&message["status"]);
    assert!(["expired", "failed"].contains(&status), "{status}");
    receiver.event_of(&id, &format!("message.{status}")).await;
}
