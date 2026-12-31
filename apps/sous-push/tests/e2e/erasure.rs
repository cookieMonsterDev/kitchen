//! Forgetting a user.

use serde_json::{Value, json};

use crate::{
    sim::behaviour::{Rule, Service},
    support::{
        ANN, BOB, Database, Feature, Providers, ServerConfig, WebhookReceiver, apns_token,
        eventually, ipad, list, message_to, only_delivery, start_server, steps, unavailable,
        user_path, with,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_of_a_user_is_left() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.turn_on(Feature::ClearEverywhere).start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let read = format!("{}/read", user_path(ANN));
    let what = json!({ "replace_key": "order-1" });
    let answer = api.post(&read, &what).await.expect(200);
    assert_eq!(answer["cleared"], 1);
    api.register(BOB, "phone", &ipad(2)).await;
    let to_both = with(message_to(ANN), json!({ "to": { "users": [ANN, BOB] } }));
    let finished = api.send(&to_both).await;
    api.finished(&finished).await;
    providers.follow([Rule::answer(Service::Apns, unavailable()).device(apns_token(1))]);
    let waiting = api.send(&to_both).await;
    api.has_status(&waiting, "waiting").await;

    let answer = api.delete(&user_path(ANN)).await.expect(202);
    assert_eq!(answer, json!({ "status": "erasing" }));
    let devices = api.get(&user_path(ANN)).await;
    if devices.status == 200 {
        assert!(list(&devices.body["devices"]).is_empty());
    }
    let erased = receiver.event("user.erased", |data| data["user"] == ANN);
    assert_eq!(erased.await["app"], "shop");

    let message = api.finished(&waiting).await;
    assert_eq!(message["accepted"], 1);
    for id in [&finished, &waiting] {
        let message = api.message(id).await.to_string();
        assert!(!message.contains(ANN), "{message}");
        assert!(message.contains(BOB), "{message}");
        let why = api.why(id, ANN).await.expect(200);
        assert_eq!(why["status"], Value::Null);
        assert_eq!(why["deliveries"], json!([]));
        assert_eq!(why["reason"]["code"], "not_a_recipient");
        let sentence = why["reason"]["sentence"].as_str().unwrap();
        assert!(sentence.contains("whose data was deleted"), "{sentence}");
    }
    eventually("no row with the user", async || {
        let Some(rows) = database.rows().await else {
            return Some(());
        };
        let hexadecimal = hex::encode(ANN);
        let is_left = |(_, row): &(&str, String)| row.contains(ANN) || row.contains(&hexadecimal);
        (!rows.iter().any(is_left)).then_some(())
    })
    .await;

    let later = api.deliver(&message_to(ANN)).await;
    assert_eq!(later["reason"]["code"], "no_device");

    // The same person can come back.
    providers.follow([]);
    api.register(ANN, "phone", &ipad(1)).await;
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["sent", "accepted"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_only_for_an_erased_user_is_cancelled() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    providers.follow([Rule::answer(Service::Apns, unavailable())]);
    let id = api.send(&message_to(ANN)).await;
    api.has_status(&id, "waiting").await;

    api.delete(&user_path(ANN)).await.expect(202);
    let message = api.finished(&id).await;

    assert_eq!(message["status"], "cancelled");
    let is_forgotten = message["deliveries"] == Value::Null
        || list(&message["deliveries"]).is_empty()
        || only_delivery(&message)["user"] != ANN;
    assert!(is_forgotten, "{message}");
    receiver.event_of(&id, "message.cancelled").await;
}
