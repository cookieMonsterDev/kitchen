//! What arrives at push services for the web, and what each of their answers means.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sqlx::Executor;

use crate::{
    sim::{
        behaviour::{Answer, Behaviour, Rule, Service},
        subscription::Subscription,
    },
    support::{
        ANN, BOB, Database, Providers, ServerConfig, WebhookReceiver, device_path, is_image_tested,
        list, message_to, only_delivery, start_server, steps, text, with,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_encrypted_and_declarative() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "browser", &providers.browser(1)).await;
    let message = with(
        message_to(ANN),
        json!({
            "title": "Title", "text": "Text", "data": { "order": "1042" }, "urgency": "urgent",
            "expires_in": 3600, "replace_key": "order-1042",
            "link": "https://shop.example/orders/1042",
        }),
    );

    let id = api.send(&message).await;
    let finished = api.finished(&id).await;

    let [push] = &providers.requests(Service::WebPush)[..] else {
        panic!("one push was expected");
    };
    assert_eq!(push.method, "POST");
    let seconds: u32 = push.header("ttl").unwrap().parse().unwrap();
    assert!((3590..=3600).contains(&seconds), "what is left: {seconds}");
    assert_eq!(push.header("urgency"), Some("high"));
    let topic = push.header("topic").unwrap();
    assert!(
        !topic.contains("order"),
        "the push service can read it: {topic}"
    );
    let mut content = push.content.clone();
    let notification = &mut content["notification"];
    let ours = notification["data"]["sous_push"].take();
    assert_eq!(ours["id"], id.as_str());
    let tag = notification["tag"].take();
    assert!(!text(&tag).is_empty());
    let expected = json!({
        "web_push": 8030,
        "notification": {
            "title": "Title",
            "body": "Text",
            "navigate": "https://shop.example/orders/1042",
            "tag": null,
            "data": { "order": "1042", "sous_push": null },
        },
        "mutable": true,
    });
    assert_eq!(content, expected);
    assert_eq!(only_delivery(&finished)["provider"], "web_push");
    assert_eq!(steps(&only_delivery(&finished)), ["sent", "accepted"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgency_and_the_default_link_reach_the_browser() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "browser", &providers.browser(1)).await;

    for (urgency, header) in [("low", "low"), ("normal", "normal"), ("urgent", "high")] {
        let changes = json!({ "urgency": urgency, "expires_in": 0 });
        api.deliver(&with(message_to(ANN), changes)).await;
        let pushes = providers.requests(Service::WebPush);
        let push = pushes.last().unwrap();
        assert_eq!(push.header("urgency"), Some(header));
        assert_eq!(push.header("ttl"), Some("0"));
        let link = &push.content["notification"]["navigate"];
        assert!(text(link).starts_with("https://shop.example"), "{link}");
    }

    // The services cache the check of a token, and Apple wants the same one for an hour.
    let pushes = providers.requests(Service::WebPush);
    let tokens: BTreeSet<_> = pushes
        .iter()
        .map(|push| push.header("authorization"))
        .collect();
    assert_eq!(tokens.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_small_push_server_can_have_only_http1() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let browser = providers.browser_at_small_server(1);
    api.register(ANN, "browser", &browser).await;

    for _ in 0..3 {
        assert_eq!(api.deliver(&message_to(ANN)).await["status"], "accepted");
    }

    let pushes = providers.requests(Service::WebPush);
    let connections: BTreeSet<_> = pushes.iter().map(|push| push.connection).collect();
    assert_eq!((pushes.len(), connections.len()), (3, 1));
}

/// One of each kind. The tests of the provider have all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_of_a_push_service_end_a_delivery_with_their_reason() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let elsewhere = Answer::new(307).header("location", "https://push.example/other");
    let cases = [
        (Answer::new(410), "device_gone"),
        (Answer::new(403), "credentials_refused"),
        (elsewhere, "endpoint_redirected"),
        (Answer::new(500), "provider_unavailable"),
    ];
    let rules = cases.iter().enumerate().map(|(number, (answer, _))| {
        let device = Subscription(number as u64).device();
        Rule::answer(Service::WebPush, answer.clone()).device(device)
    });
    providers.follow(rules.collect::<Vec<_>>());

    for (number, (answer, reason)) in cases.iter().enumerate() {
        let user = format!("{ANN}-{number}");
        let browser = providers.browser(number as u32);
        api.register(&user, "browser", &browser).await;
        let message = with(message_to(&user), json!({ "expires_in": 5 }));
        let delivery = api.deliver(&message).await;
        let expected = ["sent".to_owned(), format!("failed {reason}")];
        assert_eq!(steps(&delivery), expected, "{answer:?}");
        let device = api.device(&user, "browser").await.expect(200);
        let is_removed = !device["removed"].is_null();
        assert_eq!(is_removed, *reason == "device_gone", "{answer:?}");
    }
    assert_eq!(providers.requests(Service::WebPush).len(), cases.len());
}

/// Only after the server accepted something does a 404 say something about the device.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_endpoint_is_gone_when_its_server_works() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "browser", &providers.browser(1)).await;
    api.register(BOB, "browser", &providers.browser(2)).await;
    let device = Subscription(2).device();
    providers.follow([Rule::answer(Service::WebPush, Answer::new(404)).device(device)]);

    assert_eq!(api.deliver(&message_to(ANN)).await["status"], "accepted");
    let delivery = api.deliver(&message_to(BOB)).await;

    assert_eq!(steps(&delivery), ["sent", "failed device_gone"]);
    let device = api.device(BOB, "browser").await.expect(200);
    assert_ne!(device["removed"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_throttled_push_service_gets_a_pause() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "browser", &providers.browser(1)).await;
    let throttled = Answer::new(429).retry_after(120);
    providers.follow([Rule::answer(Service::WebPush, throttled)]);

    let id = api.send(&message_to(ANN)).await;
    let delivery = only_delivery(&api.has_status(&id, "waiting").await);
    assert_eq!(steps(&delivery), ["sent", "waiting provider_throttled"]);

    let other = api.send(&message_to(ANN)).await;
    let delivery = only_delivery(&api.has_status(&other, "waiting").await);
    assert_eq!(steps(&delivery), ["waiting provider_throttled"]);
    assert_eq!(providers.requests(Service::WebPush).len(), 1);
}

/// Browsers keep the key with which they subscribed, and their push service refuses every other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_changes_its_vapid_key_without_losing_browsers() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let start_with = async |keys: Value| {
        ServerConfig::new(&database, &providers, &receiver)
            .shop(|shop| shop.set("web_push", "keys", keys))
            .start()
            .await
    };
    let to_both = with(message_to(ANN), json!({ "to": { "users": [ANN, BOB] } }));

    let server = start_with(providers.old_vapid_key()).await;
    let api = server.api();
    let old_browser = providers.old_browser(1);
    api.register(ANN, "browser", &old_browser).await;
    assert_eq!(api.deliver(&message_to(ANN)).await["status"], "accepted");
    server.stop();

    // With two keys, only the site knows which one a browser has.
    let server = start_with(providers.both_vapid_keys()).await;
    let api = server.api();
    let mut browser = providers.browser(2);
    let path = device_path(BOB, "browser");
    for unknown in [Value::Null, json!("B".repeat(87))] {
        browser["address"]["web_push"]["vapid_key"] = unknown;
        let answer = api.put(&path, &browser).await;
        assert!(answer.body.to_string().contains("vapid_key"));
        answer.refused(422, "invalid_request");
    }
    browser["address"]["web_push"]["vapid_key"] = json!(providers.vapid_public_key());
    api.register(BOB, "browser", &browser).await;
    let message = api.finished(&api.send(&to_both).await).await;
    assert_eq!(message["accepted"], 2, "{message}");
    server.stop();

    // The old key is taken away too early.
    let server = start_with(providers.app().get("web_push", "keys")).await;
    let api = server.api();
    let message = api.finished(&api.send(&to_both).await).await;
    assert_eq!(
        (&message["accepted"], &message["failed"]),
        (&json!(1), &json!(1))
    );
    let deliveries = list(&message["deliveries"]);
    let of_ann = deliveries.iter().find(|delivery| delivery["user"] == ANN);
    assert_eq!(steps(of_ann.unwrap()), ["failed vapid_key_missing"]);
    let device = api.device(ANN, "browser").await.expect(200);
    assert_eq!(device["removed"], Value::Null, "the key can come back");
}

/// A device chooses its endpoint, so it must not lead into the private network.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endpoint_in_a_private_network_is_never_called() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        // The other providers and the webhook need this machine by its address.
        .set(
            "ALLOWED_PRIVATE_ADDRESSES",
            "127.0.0.1/32 host.docker.internal",
        )
        .start()
        .await;
    let api = server.api();
    let path = format!("/v1/apps/shop/users/{ANN}/devices/browser");

    for host in ["10.0.0.1", "169.254.169.254", "[::1]", "[::ffff:10.0.0.1]"] {
        let browser = providers.browser_of(host, 1);
        let answer = api.put(&path, &browser).await;
        answer.refused(422, "invalid_request");
    }

    // The name also has the address ::1, which is not allowed.
    api.register(ANN, "browser", &providers.browser_of("localhost", 1))
        .await;
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["failed endpoint_blocked"]);
    assert!(
        !delivery.to_string().contains("::1"),
        "it shows the private network"
    );
    assert!(providers.requests(Service::WebPush).is_empty());
}

/// Parsers of URLs differ in what a host may have. A device must not be able to stop the node with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endpoint_without_a_usable_host_is_refused() {
    let (database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let path = format!("/v1/apps/shop/users/{ANN}/devices/browser");
    for host in ["push{1}", "push`1", "push\"1", "push%7B1"] {
        let answer = api.put(&path, &providers.browser_of(host, 1)).await;
        answer.refused(422, "invalid_request");
    }

    // A row that another version stored can still have one.
    api.register(ANN, "browser", &providers.browser(1)).await;
    let Some(mut connection) = database.connect().await else {
        return;
    };
    let update = "UPDATE devices SET address = 'https://push{1}.example/1'";
    connection.execute(update).await.unwrap();
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["failed address_invalid"]);
    assert_eq!(server.status("/health/live").await, Some(200));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_large_push_service_has_its_own_rules() {
    if !is_image_tested() {
        eprintln!("skipped, because only a container can have other names for this machine");
        return;
    }
    const MOZILLA: &str = "updates.push.services.mozilla.com";
    const APPLE: &str = "web.push.apple.com";
    const MICROSOFT: &str = "wns2-par02p.notify.windows.com";
    const MICROSOFT_IN_DUBLIN: &str = "wns2-db5p.notify.windows.com";
    const GOOGLE: &str = "fcm.googleapis.com";
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .redirect(MOZILLA)
        .redirect(APPLE)
        .redirect(MICROSOFT)
        .redirect(MICROSOFT_IN_DUBLIN)
        .redirect(GOOGLE)
        .start()
        .await;
    let api = server.api();

    let blocked = Answer::new(410).header("x-wns-error-description", "Domain Blocked");
    let dropped = Answer::new(201).header("x-wns-status", "dropped");
    let throttled = Answer::new(429).json(&json!({ "reason": "TooManyRequests" }));
    // The last two stop their targets, so each has its own.
    let cases = [
        (MOZILLA, Answer::new(404), "device_gone"),
        (APPLE, Answer::new(404), "device_gone"),
        (GOOGLE, Answer::new(404), "device_gone"),
        (APPLE, throttled, "device_throttled"),
        (MICROSOFT, dropped, "dropped_by_provider"),
        (MICROSOFT, Answer::new(406), "provider_throttled"),
        (MICROSOFT_IN_DUBLIN, blocked, "domain_blocked"),
    ];
    for (number, (host, answer, reason)) in cases.into_iter().enumerate() {
        let user = format!("{ANN}-{number}");
        let browser = providers.browser_of(host, number as u32);
        api.register(&user, "browser", &browser).await;
        providers.follow([Rule::answer(Service::WebPush, answer.clone())]);
        let message = with(message_to(&user), json!({ "expires_in": 5 }));
        let delivery = api.deliver(&message).await;
        let last = list(&delivery["story"]).last().unwrap();
        assert_eq!(last["reason"]["code"], reason, "{host}: {answer:?}");
        let device = api.device(&user, "browser").await.expect(200);
        let is_removed = !device["removed"].is_null();
        assert_eq!(is_removed, reason == "device_gone", "{host}: {answer:?}");
    }
    providers.behave(Behaviour::default());
}
