//! What arrives at Apple, and what each of its answers means.

use std::collections::BTreeSet;

use futures_util::future::join_all;
use jiff::Timestamp;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    sim::{
        behaviour::{Answer, Behaviour, Ending, Rule, Service},
        credentials::TOPICS,
        record::Outcome,
    },
    support::{
        ANN, CONTENT_MARKER, Database, Providers, ServerConfig, WebhookReceiver, apns_token, ipad,
        iphone, list, message_to, only_delivery, sandbox, start_server, steps, story, text, time,
        with,
    },
};

fn refused(status: u16, reason: &str) -> Answer {
    Answer::new(status).json(&json!({ "reason": reason }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_exactly_what_apple_documents() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &iphone(1)).await;
    let title = format!("Title {CONTENT_MARKER} \"quoted\" \u{1f355}");
    let message = json!({
        "to": { "user": ANN },
        "title": title,
        "subtitle": "Subtitle",
        "text": "Text\nwith two lines",
        "data": { "order": "1042" },
        "category": "orders",
        "urgency": "urgent",
        "expires_in": 3600,
        "replace_key": "order-1042",
        "link": "https://shop.example/orders/1042",
    });

    let id = api.send(&message).await;
    let finished = api.finished(&id).await;

    let [push] = &providers.requests(Service::Apns)[..] else {
        panic!("one push was expected");
    };
    assert_eq!(push.method, "POST");
    assert_eq!(push.path, format!("/3/device/{}", apns_token(1)));
    assert_eq!(push.header("apns-topic"), Some(TOPICS[0]));
    assert_eq!(push.header("apns-push-type"), Some("alert"));
    assert_eq!(push.header("apns-priority"), Some("10"));
    let expires_at: i64 = push.header("apns-expiration").unwrap().parse().unwrap();
    let created_at = time(&finished["created_at"]).as_second();
    assert!(
        (3600..=3601).contains(&(expires_at - created_at)),
        "{expires_at}"
    );
    let collapse_id = push.header("apns-collapse-id").unwrap();
    assert!((1..=64).contains(&collapse_id.len()), "{collapse_id}");
    assert!(!collapse_id.contains("order-1042"), "it is not our secret");
    let mut content = push.content.clone();
    let ours = content
        .as_object_mut()
        .unwrap()
        .remove("sous_push")
        .unwrap();
    assert_eq!(ours["id"], id.as_str());
    let expected = json!({
        "aps": {
            "alert": { "title": title, "subtitle": "Subtitle", "body": "Text\nwith two lines" },
            "sound": "default",
            "thread-id": "orders",
            "interruption-level": "time-sensitive",
        },
        "order": "1042",
    });
    assert_eq!(content, expected);

    assert_eq!(finished["status"], "accepted");
    assert_eq!(
        (&finished["recipients"], &finished["accepted"]),
        (&json!(1), &json!(1))
    );
    let delivery = only_delivery(&finished);
    assert_eq!(delivery["user"], ANN);
    assert_eq!(delivery["device"], "phone-1");
    assert_eq!(delivery["provider"], "apns");
    assert_eq!(delivery["tries"], 1);
    assert_eq!(steps(&delivery), ["sent", "accepted"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgency_and_expiry_become_headers_of_apple() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;

    let cases = [
        ("low", "5", "passive"),
        ("normal", "10", "active"),
        ("urgent", "10", "time-sensitive"),
    ];
    for (index, (urgency, priority, level)) in cases.into_iter().enumerate() {
        let message = with(
            message_to(ANN),
            json!({ "urgency": urgency, "expires_in": 0 }),
        );
        api.deliver(&message).await;
        let pushes = providers.requests(Service::Apns);
        let push = &pushes[index];
        assert_eq!(push.header("apns-priority"), Some(priority), "{urgency}");
        assert_eq!(push.content["aps"]["interruption-level"], level);
        assert_eq!(push.header("apns-expiration"), Some("0"));
    }

    api.deliver(&message_to(ANN)).await;
    let pushes = providers.requests(Service::Apns);
    let expires_at: i64 = pushes[3]
        .header("apns-expiration")
        .unwrap()
        .parse()
        .unwrap();
    let day = 24 * 60 * 60;
    let left = expires_at - Timestamp::now().as_second();
    assert!(
        (day - 20..=day + 1).contains(&left),
        "a day is the default: {left}"
    );
    assert_eq!(pushes[3].content["aps"]["interruption-level"], "active");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_kind_of_apple_device_has_its_topic_and_environment() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let mac = with(ipad(1), json!({ "platform": "macos" }));
    api.register(ANN, "mac", &mac).await;
    api.register(ANN, "xcode", &sandbox(2)).await;

    let id = api.send(&message_to(ANN)).await;
    assert_eq!(api.finished(&id).await["accepted"], 2);

    let [push] = &providers.requests(Service::Apns)[..] else {
        panic!("one push was expected");
    };
    assert_eq!(push.header("apns-topic"), Some(TOPICS[1]));
    let [push] = &providers.requests(Service::ApnsSandbox)[..] else {
        panic!("one push to the sandbox was expected");
    };
    assert_eq!(push.header("apns-topic"), Some(TOPICS[0]));
    assert_eq!(push.device, apns_token(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replace_key_gives_messages_the_same_id_at_apple() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;

    for key in ["chat-1", "chat-1", "chat-2"] {
        let message = with(message_to(ANN), json!({ "replace_key": key }));
        api.deliver(&message).await;
    }
    api.deliver(&message_to(ANN)).await;
    api.deliver(&message_to(ANN)).await;

    let pushes = providers.requests(Service::Apns);
    let collapse_ids: Vec<_> = pushes
        .iter()
        .map(|push| push.header("apns-collapse-id").unwrap())
        .collect();
    assert_eq!(collapse_ids[0], collapse_ids[1]);
    // A message without a key has an ID too, so that a repeat after a crash is not shown twice.
    let different: BTreeSet<_> = collapse_ids.iter().collect();
    assert_eq!(different.len(), 4, "{collapse_ids:?}");
    let apns_ids: BTreeSet<_> = pushes
        .iter()
        .map(|push| push.header("apns-id").unwrap())
        .inspect(|id| assert!(Uuid::try_parse(id).is_ok(), "{id}"))
        .collect();
    assert_eq!(apns_ids.len(), 5);
}

/// One of each kind. The tests of the provider have all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_of_apple_end_a_delivery_with_their_reason() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    let timestamp = Timestamp::now().as_millisecond() + 60_000;
    let gone = json!({ "reason": "Unregistered", "timestamp": timestamp });
    let gone = Answer::new(410).json(&gone);
    #[rustfmt::skip]
    let cases = [
        (gone, "device_gone", "Unregistered"),
        (refused(400, "BadDeviceToken"), "address_invalid", "BadDeviceToken"),
        (refused(413, "PayloadTooLarge"), "payload_too_large", "PayloadTooLarge"),
        (refused(503, "Shutdown"), "provider_unavailable", "Shutdown"),
    ];
    let rules = cases.iter().enumerate().map(|(number, (answer, ..))| {
        Rule::answer(Service::Apns, answer.clone()).device(apns_token(number as u32))
    });
    providers.follow(rules.collect::<Vec<_>>());

    for (number, (_, reason, words)) in cases.iter().enumerate() {
        let user = format!("{ANN}-{number}");
        api.register(&user, "phone", &ipad(number as u32)).await;
        // It ends before any second try, so what would wait fails at once.
        let message = with(message_to(&user), json!({ "expires_in": 5 }));
        let id = api.send(&message).await;
        let finished = api.finished(&id).await;
        assert_eq!(finished["status"], "failed", "{reason}");
        let delivery = only_delivery(&finished);
        let last = list(&delivery["story"]).last().unwrap();
        assert_eq!(last["step"], "failed", "{delivery}");
        assert_eq!(last["reason"]["code"], *reason, "{delivery}");
        assert_eq!(last["reason"]["answer"], *words, "{delivery}");
        assert!(!text(&last["reason"]["sentence"]).is_empty());

        let event = receiver.event_of(&id, "message.failed").await;
        assert_eq!(event["problems"][0]["reason"], *reason);
        let is_removed = !api.device(&user, "phone").await.expect(200)["removed"].is_null();
        assert_eq!(is_removed, *reason == "device_gone", "{reason}");
    }
    let removed = receiver.event("device.removed", |_| true).await;
    assert_eq!(removed["reason"], "device_gone");
    assert_eq!(receiver.events("device.removed").len(), 1);
    assert_eq!(providers.requests(Service::Apns).len(), cases.len());
}

/// The app may have registered again since Apple found out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_that_registered_after_the_time_of_apple_stays() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;
    let hour_ago = Timestamp::now().as_millisecond() - 3_600_000;
    let body = json!({ "reason": "Unregistered", "timestamp": hour_ago });
    providers.follow([Rule::answer(Service::Apns, Answer::new(410).json(&body))]);

    let delivery = api.deliver(&message_to(ANN)).await;

    assert_eq!(steps(&delivery), ["sent", "failed device_registered_again"]);
    assert_eq!(
        api.device(ANN, "phone-1").await.expect(200)["removed"],
        Value::Null
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tries_again_after_the_time_that_apple_asks_for() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;
    let answer = refused(503, "ServiceUnavailable");
    providers.follow([Rule::answer(Service::Apns, answer).times(1)]);

    let id = api.send(&message_to(ANN)).await;
    let waiting = api.has_status(&id, "waiting").await;
    let delivery = only_delivery(&waiting);
    assert_eq!(steps(&delivery), ["sent", "waiting provider_unavailable"]);
    let delivery = only_delivery(&api.finished(&id).await);

    let expected = [
        "sent",
        "waiting provider_unavailable",
        "retried",
        "accepted",
    ];
    assert_eq!(steps(&delivery), expected);
    assert_eq!(delivery["tries"], 2);
    let story = story(&delivery);
    assert_eq!(story[1]["reason"]["answer"], "ServiceUnavailable");
    assert_eq!(story[2]["try"], 2);
    // The configured 10 seconds, or up to a fifth more.
    let planned = time(&story[1]["until"]).duration_since(time(&story[1]["at"]));
    assert!(
        (10.0..=12.1).contains(&planned.as_secs_f64()),
        "{planned:?}"
    );
    assert!(time(&story[2]["at"]) >= time(&story[1]["until"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_apple_refuses_raises_an_alert_and_pauses_only_its_target() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    // The key of the sandbox, with the ID of the other one.
    let key = providers.app().get("apns", "sandbox_key");
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|shop| shop.set("apns", "key", key))
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;
    api.register(ANN, "xcode", &sandbox(2)).await;

    let to_phone = json!({ "to": { "device": { "user": ANN, "device": "phone-1" } } });
    let message = with(message_to(ANN), to_phone);
    let expiring = with(message.clone(), json!({ "expires_in": 5 }));
    let delivery = api.deliver(&expiring).await;
    assert_eq!(steps(&delivery), ["sent", "failed credentials_refused"]);

    // Later ones ask nobody while the target is paused.
    let requests = providers.requests(Service::Apns).len();
    let id = api.send(&message).await;
    let waiting = only_delivery(&api.has_status(&id, "waiting").await);
    assert_eq!(steps(&waiting), ["waiting credentials_refused"]);
    assert_eq!(providers.requests(Service::Apns).len(), requests);

    let alert = receiver
        .event("provider.alert", |alert| alert["provider"] == "apns")
        .await;
    assert_eq!(alert["app"], "shop");
    assert_eq!(alert["reason"], "credentials_refused");
    let targets = api.providers().await.to_string();
    assert!(targets.contains("credentials_refused"), "{targets}");

    let to_xcode = json!({ "to": { "device": { "user": ANN, "device": "xcode" } } });
    let delivery = api.deliver(&with(message_to(ANN), to_xcode)).await;
    assert_eq!(delivery["status"], "accepted");
    assert!(!providers.take_notes().is_empty());
}

/// Apple allows one request until it has seen a valid token, and then more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn respects_the_streams_of_a_new_connection_and_reuses_the_token() {
    const MESSAGES: usize = 200;
    let (_database, providers, _receiver, server) = start_server().await;
    providers.behave(Behaviour {
        streams: 20,
        delay_ms: 5..=10,
        ..Behaviour::default()
    });
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;

    let messages = vec![message_to(ANN); MESSAGES];
    let batch = json!({ "messages": messages });
    let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
    let accepted = accepted.expect(202);
    let ids = list(&accepted["messages"]).iter();
    join_all(ids.map(async |message| api.finished(text(&message["id"])).await)).await;

    let pushes = providers.requests(Service::Apns);
    assert_eq!(pushes.len(), MESSAGES);
    assert!(
        pushes
            .iter()
            .all(|push| push.outcome == Outcome::Answered(200))
    );
    let tokens: BTreeSet<_> = pushes
        .iter()
        .map(|push| push.header("authorization"))
        .collect();
    assert_eq!(tokens.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeats_at_once_what_a_closing_connection_did_not_process() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;
    api.deliver(&message_to(ANN)).await;
    let goodbye = Ending::GoAway {
        text: r#"{"reason":"Shutdown"}"#.into(),
        answer: None,
    };
    providers.follow([Rule::new(Service::Apns, goodbye).times(1)]);

    let sent_at = Timestamp::now();
    let id = api.send(&message_to(ANN)).await;
    let delivery = only_delivery(&api.finished(&id).await);

    assert_eq!(delivery["status"], "accepted");
    assert_eq!(
        delivery["tries"], 1,
        "a request that nobody processed is no try"
    );
    let took = Timestamp::now().duration_since(sent_at).as_secs_f64();
    assert!(took < 5.0, "{took}");
    let pushes = providers.requests(Service::Apns);
    let connections: BTreeSet<_> = pushes.iter().map(|push| push.connection).collect();
    assert_eq!(connections.len(), 2);
    assert_eq!(providers.repeats(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes a minute"]
async fn a_target_works_again_after_the_reason_is_gone() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;
    let answer = refused(403, "InvalidProviderToken");
    providers.follow([Rule::answer(Service::Apns, answer).times(1)]);

    let id = api.send(&message_to(ANN)).await;
    let is_apns = |event: &Value| event["provider"] == "apns";
    receiver.event("provider.alert", is_apns).await;
    let patience = std::time::Duration::from_secs(100);
    let finished = api.finished_within(patience, &id).await;

    assert_eq!(finished["status"], "accepted");
    let recovered = receiver.event("provider.recovered", is_apns).await;
    assert_eq!(recovered["reason"], "credentials_refused");
}
