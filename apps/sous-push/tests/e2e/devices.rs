//! Registering devices.

use serde_json::{Value, json};

use crate::{
    sim::behaviour::Service,
    support::{
        ANN, App, BOB, Database, Providers, ServerConfig, WebhookReceiver, android, apns_token,
        device_path, fcm_token, ipad, iphone, list, message_to, only_delivery, start_server, steps,
        text, time, user_path, with,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_is_registered_replaced_read_and_removed() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    let path = device_path(ANN, "phone-1");

    let created = api.put(&path, &iphone(1)).await.expect(201);
    assert_eq!(created["id"], "phone-1");
    assert_eq!(created["user"], ANN);
    assert_eq!(created["platform"], "ios");
    assert_eq!(created["provider"], "apns");
    assert_eq!(created["removed"], Value::Null);
    time(&created["registered_at"]);
    assert_same(&created, &api.get(&path).await.expect(200));

    let replaced = api.put(&path, &android(1)).await.expect(200);
    assert_eq!(replaced["platform"], "android");
    assert_eq!(replaced["provider"], "fcm");
    assert!(time(&replaced["registered_at"]) >= time(&created["registered_at"]));
    let user = api.user(ANN).await;
    assert_eq!(list(&user["devices"]).len(), 1);

    let removed = api.delete(&path).await;
    assert!([200, 204].contains(&removed.status), "{removed:?}");
    let user = api.user(ANN).await;
    let removed = &list(&user["devices"])[0]["removed"];
    assert!(removed.to_string().contains("unregistered"), "{removed}");
    assert!(
        receiver.events("device.removed").is_empty(),
        "nobody has to be told"
    );

    for answer in [&created, &replaced, &user] {
        let answer = answer.to_string();
        assert!(
            !answer.contains("facade"),
            "an address is never returned: {answer}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_can_get_its_id_here() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    let path = format!("{}/devices", user_path(ANN));

    let first = api.post(&path, &ipad(1)).await.expect(201);
    let second = api.post(&path, &ipad(2)).await.expect(201);

    assert_ne!(first["id"], second["id"]);
    let device = api.device(ANN, text(&first["id"])).await;
    assert_same(&first, &device.expect(200));
    let unknown = api.device(ANN, "unknown").await;
    unknown.refused(404, "not_found");
}

/// The device itself has more fields than the answer to its registration.
#[track_caller]
fn assert_same(registered: &Value, device: &Value) {
    for (name, value) in registered.as_object().unwrap() {
        assert_eq!(&device[name], value, "{name}");
    }
}

/// A phone changes its owner, or its user logs in to another account.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_belongs_to_the_last_registration() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone-1", &ipad(1)).await;
    api.register(BOB, "phone-1", &ipad(1)).await;

    let removed = receiver.event("device.removed", |data| data["user"] == ANN);
    let removed = removed.await;
    assert_eq!(removed["reason"], "registered_elsewhere");
    assert_eq!(removed["device"], "phone-1");
    assert_eq!(removed["platform"], "ios");
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "failed");
    let steps_of_ann = steps(&only_delivery(&finished));
    assert_eq!(steps_of_ann, ["failed all_devices_removed"]);
    assert_eq!(api.deliver(&message_to(BOB)).await["status"], "accepted");
    assert_eq!(providers.requests(Service::Apns).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_address_replaces_the_old_one_of_the_same_phone() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "old", &android(1)).await;

    let device = with(ipad(1), json!({ "replaces": fcm_token(1) }));
    api.register(ANN, "new", &device).await;
    let id = api.send(&message_to(ANN)).await;
    api.finished(&id).await;

    let old = api.device(ANN, "old").await.expect(200);
    assert!(
        old["removed"].to_string().contains("replaced_registration"),
        "{old}"
    );
    assert!(providers.requests(Service::Fcm).is_empty());
    assert_eq!(providers.accepted(Service::Apns)[0].device, apns_token(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_has_at_most_a_hundred_devices() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    for number in 0..=100 {
        api.register(ANN, &format!("phone-{number}"), &ipad(number))
            .await;
    }

    let removed = receiver.event("device.removed", |_| true).await;
    assert_eq!(removed["device"], "phone-0");
    assert_eq!(removed["reason"], "too_many_devices");
    let user = api.user(ANN).await;
    let devices = list(&user["devices"]).iter();
    let working = devices.filter(|device| device["removed"].is_null());
    assert_eq!(working.count(), 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_registrations_are_refused() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let path = device_path(ANN, "phone-1");
    let apns = |token: Value, environment: &str| {
        let address = json!({ "token": token, "environment": environment });
        json!({ "platform": "ios", "address": { "apns": address } })
    };
    let browser = |name: &str, value: &str| {
        let mut browser = providers.browser(1);
        *browser.pointer_mut(name).unwrap() = value.into();
        browser
    };
    let attributes: serde_json::Map<_, _> = (0..51)
        .map(|number| (format!("a{number}"), json!(1)))
        .collect();
    let endpoint = "/address/web_push/endpoint";
    let long_endpoint = format!("https://push.example/{}", "a".repeat(1000));

    let cases = [
        json!({}),
        json!({ "platform": "ios" }),
        with(ipad(1), json!({ "platform": "toaster" })),
        with(ipad(1), json!({ "address": {} })),
        with(ipad(1), json!({ "unknown": 1 })),
        with(ipad(1), json!({ "language": "no language" })),
        with(ipad(1), json!({ "time_zone": "Europe/Atlantis" })),
        with(ipad(1), json!({ "attributes": attributes })),
        with(ipad(1), json!({ "attributes": { "a": "a".repeat(257) } })),
        with(ipad(1), json!({ "attributes": { "a": ["list"] } })),
        apns(json!("not hexadecimal"), "production"),
        apns(json!(apns_token(1)), "staging"),
        apns(json!(1), "production"),
        json!({ "platform": "android", "address": { "fcm": {} } }),
        json!({ "platform": "android", "address": { "fcm": { "token": "a", "fid": "b" } } }),
        browser(endpoint, "http://push.example/1"),
        browser(endpoint, "https://user:password@push.example/1"),
        browser(endpoint, "https://push.example/1#part"),
        browser(endpoint, "no address"),
        browser(endpoint, &long_endpoint),
        browser("/address/web_push/keys/p256dh", &"A".repeat(87)),
        browser("/address/web_push/keys/auth", "c2hvcnQ"),
    ];
    for registration in cases {
        let answer = api.put(&path, &registration).await;
        assert_eq!(answer.status, 422, "{registration}: {}", answer.body);
        answer.refused(422, "invalid_request");
    }
    api.device(ANN, "phone-1").await.refused(404, "not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_without_a_configuration_is_off() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.clone().start().await;
    server.api().register(ANN, "phone-1", &android(1)).await;
    server.stop();

    let without_fcm = |shop: App| shop.without("fcm");
    let server = config.shop(without_fcm).start().await;
    let api = server.api();
    let answer = api.put(&device_path(ANN, "phone-2"), &android(2)).await;
    let message = answer.refused(409, "feature_off");
    assert!(message.contains("apps.shop.fcm"), "{message}");

    // The device of before is still there, and the answer says why it gets nothing.
    let delivery = api.deliver(&message_to(ANN)).await;
    assert_eq!(steps(&delivery), ["failed provider_not_configured"]);
}
