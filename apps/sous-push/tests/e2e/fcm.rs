//! What arrives at Firebase, and what each of its answers means.

use std::time::Duration;

use serde_json::{Value, json};

use crate::{
    sim::{
        behaviour::{Answer, Rule, Service},
        credentials::{PROJECT_ID, TOPICS},
    },
    support::{
        ANN, BOB, Database, Providers, ServerConfig, WebhookReceiver, android, fcm_token, list,
        message_to, on_apple_through_fcm, only_delivery, start_server, steps, story, text, time,
        with,
    },
};

const FCM_ERROR: &str = "type.googleapis.com/google.firebase.fcm.v1.FcmError";

/// An error of FCM with this code.
fn error(status: u16, name: &str, code: &str) -> Answer {
    let detail = json!({ "@type": FCM_ERROR, "errorCode": code });
    let error = json!({
        "code": status, "message": "It did not work.", "status": name, "details": [detail],
    });
    Answer::new(status).json(&json!({ "error": error }))
}

fn without_details(status: u16, name: &str) -> Answer {
    let error = json!({ "code": status, "message": "It did not work.", "status": name });
    Answer::new(status).json(&json!({ "error": error }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_is_exactly_what_google_documents() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &android(1)).await;
    let message = with(
        message_to(ANN),
        json!({
            "title": "Title", "text": "Text", "data": { "order": "1042" }, "category": "orders",
            "urgency": "urgent", "expires_in": 3600, "replace_key": "order-1042",
        }),
    );

    let id = api.send(&message).await;
    let finished = api.finished(&id).await;

    let [login] = &providers.requests(Service::GoogleLogin)[..] else {
        panic!("one login was expected");
    };
    assert_eq!(login.path, "/token");
    let [push] = &providers.requests(Service::Fcm)[..] else {
        panic!("one message was expected");
    };
    assert_eq!(push.method, "POST");
    assert_eq!(
        push.path,
        format!("/v1/projects/{PROJECT_ID}/messages:send")
    );
    let mut content = push.content.clone();
    let ours = content["message"]["data"]["sous_push"].take();
    let ours: Value = serde_json::from_str(text(&ours)).unwrap();
    assert_eq!(ours["id"], id.as_str());
    let tag = content["message"]["android"]["notification"]["tag"].take();
    assert!(!text(&tag).is_empty());
    let ttl = content["message"]["android"]["ttl"].take();
    let seconds: u32 = text(&ttl).strip_suffix('s').unwrap().parse().unwrap();
    assert!((3590..=3600).contains(&seconds), "what is left: {seconds}");
    let expected = json!({
        "message": {
            "token": fcm_token(1),
            "notification": { "title": "Title", "body": "Text" },
            "android": {
                "priority": "HIGH",
                "ttl": null,
                "notification": { "tag": null, "channel_id": "orders" },
            },
            "data": { "order": "1042", "sous_push": null },
        },
    });
    assert_eq!(content, expected);
    let delivery = only_delivery(&finished);
    assert_eq!(delivery["provider"], "fcm");
    assert_eq!(steps(&delivery), ["sent", "accepted"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgency_expiry_and_replace_key_become_fields_of_android() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &android(1)).await;

    let cases = [("low", "NORMAL"), ("normal", "HIGH"), ("urgent", "HIGH")];
    for (urgency, _) in cases {
        let changes = json!({ "urgency": urgency, "expires_in": 0, "replace_key": "chat-1" });
        api.deliver(&with(message_to(ANN), changes)).await;
    }

    let pushes = providers.requests(Service::Fcm);
    let android = |index: usize| &pushes[index].content["message"]["android"];
    for (index, (_, priority)) in cases.iter().enumerate() {
        assert_eq!(android(index)["priority"], *priority);
        assert_eq!(android(index)["ttl"], "0s");
        let tag = &android(index)["notification"]["tag"];
        assert_eq!(tag, &android(0)["notification"]["tag"]);
    }
    assert_eq!(providers.requests(Service::GoogleLogin).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apple_devices_can_be_reached_through_firebase() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &on_apple_through_fcm(1)).await;

    let message = with(message_to(ANN), json!({ "title": "Title", "text": "Text" }));
    let id = api.send(&message).await;
    api.finished(&id).await;

    let [push] = &providers.requests(Service::Fcm)[..] else {
        panic!("one message was expected");
    };
    let message = &push.content["message"];
    assert_eq!(message["token"], fcm_token(1));
    let apns = &message["apns"];
    assert_eq!(apns["headers"]["apns-priority"], "10");
    let alert = json!({ "title": "Title", "body": "Text" });
    assert_eq!(apns["payload"]["aps"]["alert"], alert);
    assert_eq!(apns["payload"]["sous_push"]["id"], id.as_str());
    assert_eq!(message["android"], Value::Null);
    assert_ne!(message["apns"]["headers"]["apns-topic"], TOPICS[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installation_ids_of_firebase_are_their_own_kind_of_target() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let fid = "facadeC3d4E5f6G7h8I9j0";
    let device = json!({ "platform": "android", "address": { "fcm": { "fid": fid } } });
    api.register(ANN, "phone-1", &device).await;

    api.deliver(&message_to(ANN)).await;

    let [push] = &providers.requests(Service::Fcm)[..] else {
        panic!("one message was expected");
    };
    assert_eq!(push.content["message"]["fid"], fid);
    assert_eq!(push.content["message"]["token"], Value::Null);
}

/// One of each kind. The tests of the provider have all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_of_firebase_end_a_delivery_with_their_reason() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let cases = [
        (error(404, "NOT_FOUND", "UNREGISTERED"), "device_gone"),
        (
            error(400, "INVALID_ARGUMENT", "INVALID_ARGUMENT"),
            "address_invalid",
        ),
        (without_details(503, "UNAVAILABLE"), "provider_unavailable"),
    ];
    let rules = cases.iter().enumerate().map(|(number, (answer, _))| {
        Rule::answer(Service::Fcm, answer.clone()).device(fcm_token(number as u32))
    });
    providers.follow(rules.collect::<Vec<_>>());

    for (number, (answer, reason)) in cases.iter().enumerate() {
        let user = format!("{ANN}-{number}");
        api.register(&user, "phone", &android(number as u32)).await;
        let message = with(message_to(&user), json!({ "expires_in": 5 }));
        let delivery = api.deliver(&message).await;
        let expected = ["sent".to_owned(), format!("failed {reason}")];
        assert_eq!(steps(&delivery), expected, "{answer:?}");
        let is_removed = !api.device(&user, "phone").await.expect(200)["removed"].is_null();
        assert_eq!(is_removed, *reason == "device_gone", "{answer:?}");
    }

    // None of them stops the others.
    api.register(BOB, "phone", &android(100)).await;
    assert_eq!(api.deliver(&message_to(BOB)).await["status"], "accepted");
}

/// A wrong project or role has nothing to do with the device.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_without_a_detail_of_firebase_are_about_the_credentials() {
    for (status, name) in [(404, "NOT_FOUND"), (403, "PERMISSION_DENIED")] {
        let (_database, providers, receiver, server) = start_server().await;
        let api = server.api();
        api.register(ANN, "phone-1", &android(1)).await;
        providers.follow([Rule::answer(Service::Fcm, without_details(status, name))]);

        let message = with(message_to(ANN), json!({ "expires_in": 5 }));
        let delivery = api.deliver(&message).await;

        assert_eq!(steps(&delivery), ["sent", "failed credentials_refused"]);
        let device = api.device(ANN, "phone-1").await.expect(200);
        assert_eq!(device["removed"], Value::Null, "{status}");
        let is_fcm = |alert: &Value| alert["provider"] == "fcm";
        let alert = receiver.event("provider.alert", is_fcm).await;
        assert_eq!(alert["reason"], "credentials_refused");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_of_the_project_makes_all_wait_as_long_as_google_says() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &android(1)).await;
    let quota = without_details(429, "RESOURCE_EXHAUSTED").retry_after(75);
    providers.follow([Rule::answer(Service::Fcm, quota)]);

    let id = api.send(&message_to(ANN)).await;
    let delivery = only_delivery(&api.has_status(&id, "waiting").await);

    assert_eq!(steps(&delivery), ["sent", "waiting provider_throttled"]);
    let wait = story(&delivery)[1];
    let planned = time(&wait["until"]).duration_since(time(&wait["at"]));
    assert!(planned.as_secs_f64() >= 74.0, "{planned:?}");

    let requests = providers.requests(Service::Fcm).len();
    let other = api.send(&message_to(ANN)).await;
    let delivery = only_delivery(&api.has_status(&other, "waiting").await);
    assert_eq!(steps(&delivery), ["waiting provider_throttled"]);
    assert_eq!(providers.requests(Service::Fcm).len(), requests);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes a minute"]
async fn logs_in_again_when_google_forgot_the_access_token() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &android(1)).await;
    api.deliver(&message_to(ANN)).await;

    providers.forget_access_tokens();
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished_within(Duration::from_secs(100), &id).await;

    assert_eq!(finished["status"], "accepted");
    assert_eq!(providers.requests(Service::GoogleLogin).len(), 2);
    assert_eq!(
        providers.take_notes().len(),
        1,
        "one request had the old token"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_that_google_refuses_raises_an_alert() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let refused = Answer::new(400).json(&json!({
        "error": "invalid_grant",
        "error_description": "Invalid JWT Signature.",
    }));
    providers.follow([Rule::answer(Service::GoogleLogin, refused)]);
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.start().await;
    let api = server.api();
    api.register(ANN, "phone-1", &android(1)).await;

    let message = with(message_to(ANN), json!({ "expires_in": 5 }));
    let delivery = api.deliver(&message).await;

    let last = list(&delivery["story"]).last().unwrap();
    assert_eq!(last["reason"]["code"], "credentials_refused", "{delivery}");
    assert!(providers.requests(Service::Fcm).is_empty());
    let is_fcm = |alert: &Value| alert["provider"] == "fcm";
    let alert = receiver.event("provider.alert", is_fcm).await;
    assert_eq!(alert["reason"], "credentials_refused");
}
