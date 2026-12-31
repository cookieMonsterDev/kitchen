//! End-to-end tests for reading: what waits ends, and the notification disappears from the other devices.

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    sim::{
        behaviour::{Answer, Behaviour, Rule, Service},
        record::Recorded,
    },
    support::{
        ANN, Api, BOB, Database, Feature, Providers, Server, ServerConfig, WebhookReceiver,
        all_steps, android, apns_token, client_token, eventually, ipad, list, message_to,
        only_delivery, start_server, text, unavailable, user_path, with,
    },
};

/// A server with the feature.
async fn start() -> (Database, Providers, WebhookReceiver, Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.turn_on(Feature::ClearEverywhere).start().await;
    (database, providers, receiver, server)
}

/// Each provider has another place for `sous_push`.
fn sous_push(push: &Recorded) -> Value {
    match push.service {
        Service::Fcm => {
            let data = &push.content["message"]["data"];
            serde_json::from_str(text(&data["sous_push"])).unwrap()
        }
        Service::WebPush => push.content["notification"]["data"]["sous_push"].clone(),
        _ => push.content["sous_push"].clone(),
    }
}

fn clears(push: &Recorded) -> Vec<String> {
    let sous_push = sous_push(push);
    let ids = sous_push["clear"].as_array();
    let ids = ids.into_iter().flatten();
    ids.map(|id| text(id).to_owned()).collect()
}

fn is_silent(push: &Recorded) -> bool {
    push.header("apns-push-type") == Some("background")
}

async fn silent_updates(providers: &Providers, count: usize) -> Vec<Recorded> {
    eventually("silent updates", async || {
        let mut pushes = providers.accepted(Service::Apns);
        pushes.retain(is_silent);
        (pushes.len() >= count).then_some(pushes)
    })
    .await
}

async fn report(api: &Api, user: &str, what: Value) -> Value {
    let path = format!("{}/read", user_path(user));
    api.post(&path, &what).await.expect(200)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_was_read_disappears_from_the_other_devices() {
    let (_database, providers, _receiver, server) = start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(ANN, "tablet", &ipad(2)).await;
    api.register(ANN, "android", &android(3)).await;
    api.register(ANN, "browser", &providers.browser(4)).await;
    let sent = api.deliver(&message_to(ANN)).await;
    let id = text(&sent["id"]).to_owned();
    let pushes = providers.accepted_of(&id);
    let shown = pushes.iter().find(|push| push.service == Service::WebPush);
    // The app finds the notification by the same text.
    let tag = text(&shown.unwrap().content["notification"]["tag"]).to_owned();

    let token = client_token(ANN, json!({ "can": ["read"], "device": "phone" }));
    let client = server.api_with(&token);
    let read = json!({ "messages": [id] });
    let answer = client.post("/v1/client/read", &read).await.expect(200);
    assert_eq!(answer, json!({ "stopped": 0, "cleared": 1 }));
    let silent = silent_updates(&providers, 1).await;
    assert_eq!(silent[0].device, apns_token(2), "not the phone");
    assert_eq!(clears(&silent[0]), [&*tag]);
    let on_android = providers.wait_for(Service::Fcm, 2).await;
    assert_eq!(clears(&on_android[1]), [&*tag]);

    // A repeat of the report sends nothing.
    client.post("/v1/client/read", &read).await.expect(200);
    let next = api.deliver(&message_to(ANN)).await;
    let next = providers.accepted_of(text(&next["id"]));
    assert_eq!(next.len(), 4);
    for push in &next {
        assert_eq!(clears(push), [&*tag], "{:?}", push.service);
    }
    assert_eq!(silent_updates(&providers, 1).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_waits_when_it_is_read_is_not_sent() {
    let (_database, providers, _receiver, server) = start().await;
    providers.follow([Rule::answer(Service::Apns, unavailable())]);
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let keyed = with(message_to(ANN), json!({ "replace_key": "chat-12" }));
    let id = api.send(&keyed).await;
    api.has_status(&id, "waiting").await;
    report(&api, BOB, json!({ "messages": [id] })).await;
    api.has_status(&id, "waiting").await;
    let answer = report(&api, ANN, json!({ "replace_key": "chat-12" })).await;
    assert_eq!(answer, json!({ "stopped": 1, "cleared": 1 }));
    providers.follow([]);
    let delivery = only_delivery(&api.finished(&id).await);
    assert_eq!(delivery["status"], "skipped");
    assert_eq!(delivery["reason"]["code"], "already_read");
    let why = api.why(&id, ANN).await.expect(200);
    assert!(why.to_string().contains("already_read"), "{why}");
    assert!(providers.accepted_of(&id).is_empty());

    // The next message with the key is news, and nothing takes it away.
    let preview = api.preview(&keyed).await;
    assert_eq!(preview["counts"]["send"], 1);
    let news = api.deliver(&keyed).await;
    assert_eq!(news["status"], "accepted");
    let next = api.send(&message_to(ANN)).await;
    api.finished(&next).await;
    let next = providers.accepted_of(&next);
    assert_eq!(clears(&next[0]), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_on_its_way_is_cleared_when_it_has_arrived() {
    let (_database, providers, _receiver, server) = start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.deliver(&message_to(ANN)).await;
    providers.behave(Behaviour {
        delay_ms: 1500..=1500,
        ..Behaviour::default()
    });
    let id = api.send(&message_to(ANN)).await;
    api.has_status(&id, "sending").await;
    let answer = report(&api, ANN, json!({ "messages": [id] })).await;
    assert_eq!(answer, json!({ "stopped": 0, "cleared": 1 }));
    assert_eq!(api.finished(&id).await["status"], "accepted");
    let silent = silent_updates(&providers, 1).await;
    assert_eq!(clears(&silent[0]).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_clears_at_most_twenty_and_only_what_fits() {
    let (_database, providers, _receiver, server) = start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    for number in 0..25 {
        let key = format!("order-{number}");
        report(&api, ANN, json!({ "replace_key": key })).await;
    }
    let of = async |message: &Value| {
        let id = api.send(message).await;
        assert_eq!(api.finished(&id).await["status"], "accepted");
        providers.accepted_of(&id).remove(0)
    };
    let small = of(&message_to(ANN)).await;
    assert_eq!(clears(&small).len(), 20);

    let empty = with(message_to(ANN), json!({ "text": "x" }));
    let size = &api.preview(&empty).await["payloads"][0]["size"];
    let room = 4096 - size.as_u64().unwrap() as usize;
    let nearly_full = |free: usize| {
        let text = "x".repeat(1 + room - free);
        with(message_to(ANN), json!({ "text": text }))
    };
    for (free, count) in [(0, 0), (30, 0), (100, 3)] {
        let push = of(&nearly_full(free)).await;
        assert!(push.body.len() <= 4096, "{}", push.body.len());
        let found = clears(&push);
        // The newest ones.
        assert_eq!(found, clears(&small)[..count], "{free}");
    }
}

/// Apple allows a few silent updates an hour. The next notification does the same, and goes out at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_refuses_a_silent_update_but_takes_the_next_notification() {
    let (_database, providers, _receiver, server) = start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let sent = api.deliver(&message_to(ANN)).await;
    let busy = Answer::new(429).json(&json!({ "reason": "TooManyRequests" }));
    providers.follow([Rule::answer(Service::Apns, busy).times(1)]);
    report(&api, ANN, json!({ "messages": [sent["id"]] })).await;
    eventually("the refused silent update", async || {
        let requests = providers.requests(Service::Apns);
        requests
            .iter()
            .find(|push| is_silent(push) && !push.is_accepted())
            .cloned()
    })
    .await;
    let next = api.deliver(&message_to(ANN)).await;
    assert_eq!(all_steps(&only_delivery(&next)), Vec::<String>::new());
    let push = &providers.accepted_of(text(&next["id"]))[0];
    assert_eq!(clears(push).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_feature_reading_only_ends_what_waits() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let sent = api.deliver(&message_to(ANN)).await;
    let soon = (Timestamp::now() + SignedDuration::from_mins(5)).to_string();
    let planned = with(message_to(ANN), json!({ "send_at": soon }));
    let planned = api.send(&planned).await;
    let ids = json!({ "messages": [sent["id"], planned] });
    let answer = report(&api, ANN, ids).await;
    assert_eq!(answer, json!({ "stopped": 1, "cleared": 0 }));
    let delivery = only_delivery(&api.finished(&planned).await);
    assert_eq!(delivery["reason"]["code"], "already_read");

    let next = api.deliver(&message_to(ANN)).await;
    let next = providers.accepted_of(text(&next["id"]));
    assert!(clears(&next[0]).is_empty());
    sleep(Duration::from_secs(1)).await;
    assert_eq!(providers.requests(Service::Apns).len(), 2);
    let messages = api.get("/v1/apps/shop/messages").await.expect(200);
    assert_eq!(list(&messages["messages"]).len(), 3);
}
