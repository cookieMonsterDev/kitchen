//! End-to-end tests for "only when needed": reports of the app, and the signed events of sous-realtime.

use aws_lc_rs::hmac::{HMAC_SHA256, Key, sign};
use base64::{Engine, prelude::BASE64_STANDARD};
use jiff::{SignedDuration, Timestamp};
use reqwest::Method;
use serde_json::{Value, json};

use crate::support::{
    ANN, Api, BOB, Database, Feature, Providers, ServerConfig, WebhookReceiver, all_steps, ipad,
    message_to, only_delivery, user_path, with,
};

const EVENTS_PATH: &str = "/v1/apps/shop/user-status-events";
const REALTIME_KEY: &[u8] = b"the secret of sous-realtime";

fn asked(user: &str) -> Value {
    with(message_to(user), json!({ "only_when_needed": true }))
}

async fn report(api: &Api, user: &str, online: bool) {
    let path = format!("{}/status", user_path(user));
    let answer = api.put(&path, &json!({ "online": online })).await;
    answer.expect(204);
}

fn event(kind: &str, user: &str, at: Timestamp) -> Value {
    json!({ "type": kind, "timestamp": at.to_string(), "data": { "id": user } })
}

/// Sends events as sous-realtime does, and says whether they were taken. This signs by itself, so that
/// both sides cannot share a mistake.
async fn send_events(api: &Api, key: &[u8], sent_at: Timestamp, events: &[Value]) -> bool {
    let body = json!({
        "type": "batch",
        "timestamp": sent_at.to_string(),
        "data": { "events": events },
    });
    let body = body.to_string();
    let seconds = sent_at.as_second().to_string();
    let signed = format!("msg_e2e.{seconds}.{body}");
    let signature = sign(&Key::new(HMAC_SHA256, key), signed.as_bytes());
    let signature = format!("v1,{}", BASE64_STANDARD.encode(signature));
    let headers = [
        ("webhook-id", "msg_e2e"),
        ("webhook-timestamp", &*seconds),
        ("webhook-signature", &*signature),
    ];
    let answer = api.call(Method::POST, EVENTS_PATH, &headers, Some(body));
    let answer = answer.await;
    if answer.status == 204 {
        return true;
    }
    answer.refused(401, "unauthorized");
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_goes_only_to_a_user_who_is_not_online_after_the_wait() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.turn_on(Feature::OnlyWhenNeeded).start().await;
    let api = server.api();
    for (number, user) in [ANN, BOB].into_iter().enumerate() {
        api.register(user, "phone", &ipad(number as u32)).await;
    }

    let preview = api.preview(&asked(ANN)).await;
    assert_eq!(preview["devices"][0]["verdict"], "wait");
    assert_eq!(preview["devices"][0]["reason"]["code"], "waiting_for_user");

    // The user opens the app while the message waits, and another one closes it.
    report(&api, BOB, true).await;
    let for_ann = api.send(&asked(ANN)).await;
    let for_bob = api.send(&asked(BOB)).await;
    report(&api, ANN, true).await;
    report(&api, BOB, false).await;

    let ann = only_delivery(&api.finished(&for_ann).await);
    assert_eq!(ann["status"], "skipped");
    assert_eq!(ann["reason"]["code"], "user_online");
    assert_eq!(all_steps(&ann)[0], "waiting waiting_for_user");
    assert!(providers.accepted_of(&for_ann).is_empty());
    let why = api.why(&for_ann, ANN).await.expect(200);
    assert!(why.to_string().contains("user_online"), "{why}");

    let bob = only_delivery(&api.finished(&for_bob).await);
    assert_eq!(bob["status"], "accepted");
    assert_eq!(providers.accepted_of(&for_bob).len(), 1);

    // Any other message goes at once, whoever is online.
    let plain = api.deliver(&message_to(ANN)).await;
    assert_eq!(plain["status"], "accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_that_nobody_repeats_ends() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|app| {
            app.set("only_when_needed", "wait", 3)
                .set("only_when_needed", "online_for", 1)
        })
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    // The app crashed, so it never says that the user is gone.
    report(&api, ANN, true).await;
    let delivery = api.deliver(&asked(ANN)).await;
    assert_eq!(delivery["status"], "accepted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_of_sous_realtime_count_in_the_order_of_their_times() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let secret = format!("whsec_{}", BASE64_STANDARD.encode(REALTIME_KEY));
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|app| {
            app.set("only_when_needed", "wait", 1)
                // It does not count for these events.
                .set("only_when_needed", "online_for", 1)
                .set("only_when_needed", "realtime_secrets", secret.as_str())
        })
        .start()
        .await;
    let api = server.api();
    let realtime = server.api_with("");
    for (number, user) in [ANN, BOB].into_iter().enumerate() {
        api.register(user, "phone", &ipad(number as u32)).await;
    }

    let now = Timestamp::now();
    let ago = |seconds| now - SignedDuration::from_secs(seconds);
    let events = [
        event("user.online", ANN, ago(60)),
        event("user.online", BOB, ago(60)),
        json!({ "type": "channel.occupied", "timestamp": now.to_string(), "data": { "channel": "a" } }),
    ];
    assert!(send_events(&realtime, REALTIME_KEY, now, &events).await);
    // Another one that was tried again comes late, and Bob went offline.
    let late = [
        event("user.offline", ANN, ago(61)),
        event("user.offline", BOB, ago(30)),
    ];
    assert!(send_events(&realtime, REALTIME_KEY, now, &late).await);

    // Not signed by sous-realtime, or an old request that somebody repeats.
    let forged = [event("user.offline", ANN, now)];
    let wrong_key: &[u8] = b"the secret of somebody else";
    for (key, sent_at) in [(wrong_key, now), (REALTIME_KEY, ago(600))] {
        assert!(!send_events(&realtime, key, sent_at, &forged).await);
    }
    let answer = realtime.post(EVENTS_PATH, &json!({})).await;
    answer.refused(401, "unauthorized");

    assert_eq!(
        api.deliver(&asked(ANN)).await["reason"]["code"],
        "user_online"
    );
    assert_eq!(api.deliver(&asked(BOB)).await["status"], "accepted");
}
