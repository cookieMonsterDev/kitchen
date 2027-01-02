//! What a preview says is what happens, and "why not" says why it did not.

use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde_json::{Value, json};

use crate::{
    sim::{behaviour::Service, record::Recorded},
    support::{
        ANN, Api, BOB, Database, Providers, ServerConfig, WebhookReceiver, android, eventually,
        ipad, list, message_to, on_apple_through_fcm, only_delivery, sandbox, start_server, steps,
        story, text, with,
    },
};

/// Without what differs from message to message, from device to device and from second to second.
fn shared_part(mut content: Value) -> Value {
    let paths = [
        "/sous_push",
        "/message/token",
        "/message/fid",
        "/message/data/sous_push",
        "/message/apns/payload/sous_push",
        "/message/apns/headers/apns-expiration",
        "/message/apns/headers/apns-collapse-id",
        "/message/android/notification/tag",
        "/message/android/ttl",
        "/notification/data/sous_push",
        "/notification/tag",
    ];
    for path in paths {
        let (parent, name) = path.rsplit_once('/').unwrap();
        if let Some(Value::Object(parent)) = content.pointer_mut(parent) {
            parent.remove(name);
        }
    }
    content
}

/// Compares what a preview promised for a delivery with what the message did.
#[track_caller]
fn compare(previewed: &Value, delivery: &Value, world: &str) {
    let promised = match text(&previewed["verdict"]) {
        "send" => "accepted",
        "fail" => "failed",
        "wait" => "waiting",
        "expire" => "expired",
        "skip" => "skipped",
        other => panic!("an unknown verdict {other}"),
    };
    assert_eq!(delivery["status"], promised, "{world}");
    let last_reason = &list(&delivery["story"]).last().unwrap()["reason"];
    assert_eq!(
        &previewed["reason"]["code"], &last_reason["code"],
        "{world}"
    );
    if !previewed["reason"].is_null() {
        assert!(
            !text(&previewed["reason"]["sentence"]).is_empty(),
            "preview missing sentence: {world}"
        );
        assert!(
            !text(&last_reason["sentence"]).is_empty(),
            "story missing sentence: {world}"
        );
    }
}

/// When a message expires, or in how many seconds, as a provider gets it.
#[track_caller]
fn expiry(header: impl Fn(&str) -> Option<String>, body: &Value) -> i64 {
    let paths = [
        "/message/apns/headers/apns-expiration",
        "/message/android/ttl",
    ];
    let mut in_body = paths.iter().filter_map(|path| body.pointer(path));
    let header = ["apns-expiration", "ttl"].into_iter().find_map(header);
    let expiry = header.or_else(|| in_body.next().map(|value| text(value).to_owned()));
    let expiry = expiry.expect("each provider gets one");
    expiry.trim_end_matches('s').parse().unwrap()
}

/// `took` is the longest time between the preview and the message.
#[track_caller]
fn compare_payload(payload: &Value, push: &Recorded, took: Duration, world: &str) {
    let header = |name: &str| payload["headers"][name].as_str().map(Into::into);
    let previewed = expiry(header, &payload["body"]);
    let sent = expiry(|name| push.header(name).map(Into::into), &push.content);
    let difference = previewed.abs_diff(sent);
    assert!(
        difference <= took.as_secs() + 1,
        "{world}: {previewed} {sent}"
    );

    let previewed = shared_part(payload["body"].clone());
    assert_eq!(previewed, shared_part(push.content.clone()), "{world}");
    for (name, value) in payload["headers"].as_object().unwrap() {
        let name = name.to_lowercase();
        // These depend on the message, and the times are compared above.
        let varies = [
            "apns-expiration",
            "apns-collapse-id",
            "apns-id",
            "topic",
            "ttl",
        ];
        if !varies.contains(&name.as_str()) {
            assert_eq!(push.header(&name), value.as_str(), "{world}: {name}");
        }
    }
    assert!(
        payload["size"].as_u64() <= payload["limit"].as_u64(),
        "{world}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_names_each_device_and_sends_nothing() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(ANN, "browser", &providers.browser(1)).await;
    let to = json!({ "to": { "users": [ANN, BOB] } });

    let preview = api.preview(&with(message_to(ANN), to)).await;

    assert_eq!(preview["more"], 0);
    assert_eq!(list(&preview["devices"]).len(), 3);
    let reasons = json!({ "no_device": 1 });
    let counts = json!({ "send": 2, "wait": 0, "fail": 1, "expire": 0, "reasons": reasons });
    assert_eq!(preview["counts"], counts);
    let bob = list(&preview["devices"])
        .iter()
        .find(|device| device["user"] == BOB);
    let bob = bob.unwrap();
    assert_eq!(bob["verdict"], "fail");
    assert_eq!(bob["reason"]["code"], "no_device");
    assert!(!text(&bob["reason"]["sentence"]).is_empty());
    let sent = list(&preview["devices"])
        .iter()
        .filter(|device| device["verdict"] == "send");
    for device in sent {
        assert_eq!(device["at"], "now");
        let index = device["payload"].as_u64().unwrap() as usize;
        assert_eq!(preview["payloads"][index]["provider"], device["provider"]);
    }
    let assumptions = list(&preview["assumptions"]).iter();
    let codes: Vec<_> = assumptions
        .map(|assumption| text(&assumption["code"]))
        .collect();
    assert!(codes.contains(&"provider_decides"), "{codes:?}");
    assert!(
        !preview.to_string().contains("facade"),
        "an address is never returned"
    );

    assert!(providers.requests(Service::Apns).is_empty());
    assert!(providers.requests(Service::WebPush).is_empty());
    let messages = api.get("/v1/apps/shop/messages").await.expect(200);
    assert!(list(&messages["messages"]).is_empty());
}

/// A preview refuses what sending refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_has_the_errors_of_sending() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    let cases = [
        json!({ "to": {} }),
        json!({ "text": "a".repeat(5000) }),
        json!({ "urgency": "very" }),
    ];
    for changes in cases {
        let message = with(message_to(ANN), changes);
        let sent = api.post("/v1/apps/shop/messages", &message).await;
        let previewed = api.post("/v1/apps/shop/messages/preview", &message).await;
        assert_eq!(previewed.status, sent.status);
        assert_eq!(previewed.body, sent.body);
    }
}

/// Makes random users, devices and messages.
struct World {
    random: fastrand::Rng,
    number: u32,
}

impl World {
    async fn populate(&mut self, api: &Api, providers: &Providers) -> Vec<String> {
        let mut users = Vec::new();
        for index in 0..self.random.usize(1..=4) {
            let user = format!("{ANN}-{}-{index}", self.number);
            for device in 0..self.random.u32(0..=3) {
                let number = self.number * 100 + index as u32 * 10 + device;
                let registration = match self.random.u8(0..5) {
                    0 => ipad(number),
                    1 => sandbox(number),
                    2 => android(number),
                    3 => on_apple_through_fcm(number),
                    _ => providers.browser(number),
                };
                let device = format!("device-{device}");
                api.register(&user, &device, &registration).await;
                if self.random.u8(0..4) == 0 {
                    api.delete(&crate::support::device_path(&user, &device))
                        .await;
                }
            }
            users.push(user);
        }
        users
    }

    fn message(&mut self, users: &[String]) -> Value {
        let random = &mut self.random;
        let mut message = with(message_to(ANN), json!({ "to": { "users": users } }));
        let mut change = |name: &str, value: Value| {
            if random.bool() {
                message[name] = value;
            }
        };
        change("subtitle", json!("Subtitle"));
        change(
            "data",
            json!({ "order": "\"1042\"", "text": "\u{1f355}\n" }),
        );
        change("category", json!("orders"));
        change("urgency", json!("low"));
        change("urgency", json!("urgent"));
        change("expires_in", json!(60));
        change("replace_key", json!("order-1042"));
        change("link", json!("https://shop.example/orders/1042"));
        change("text", json!("a".repeat(2700)));
        message
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sending_does_what_the_preview_said() {
    const WORLDS: u32 = 40;
    let seed =
        std::env::var("SEED").map_or_else(|_| fastrand::u64(..), |seed| seed.parse().unwrap());
    println!("SEED={seed}");
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    let mut world = World {
        random: fastrand::Rng::with_seed(seed),
        number: 0,
    };
    for number in 1..=WORLDS {
        world.number = number;
        let users = world.populate(&api, &providers).await;
        let message = world.message(&users);
        let name = format!("SEED={seed}, world {number}: {message}");

        let start = Instant::now();
        let preview = api.preview(&message).await;
        let id = api.send(&message).await;
        let finished = api.finished(&id).await;
        let took = start.elapsed();

        let previewed = list(&preview["devices"]);
        let deliveries = list(&finished["deliveries"]);
        assert_eq!(previewed.len(), deliveries.len(), "{name}");
        for device in previewed {
            let is_same = |delivery: &&Value| {
                (&delivery["user"], &delivery["device"]) == (&device["user"], &device["device"])
            };
            let delivery = deliveries.iter().find(is_same).expect(&name);
            compare(device, delivery, &name);
        }
        let pushes = providers.accepted_of(&id);
        assert_eq!(preview["counts"]["send"], pushes.len(), "{name}");
        assert_eq!(preview["counts"]["fail"], finished["failed"], "{name}");
        for payload in list(&preview["payloads"]) {
            let is_same = |push: &&Recorded| {
                let provider = match push.service {
                    Service::Apns | Service::ApnsSandbox | Service::ApnsChannels => "apns",
                    Service::Fcm => "fcm",
                    Service::WebPush | Service::FcmTopics | Service::GoogleLogin => "web_push",
                    Service::Hms | Service::HmsLogin => "hms",
                    Service::Harmonyos => "harmonyos",
                    Service::UbuntuTouch => "ubuntu_touch",
                    Service::Wns | Service::WnsLogin => "wns",
                };
                let is_for_apple = |body: &Value| !body["message"]["apns"].is_null();
                payload["provider"] == provider
                    && is_for_apple(&payload["body"]) == is_for_apple(&push.content)
            };
            let push = pushes.iter().find(is_same).expect(&name);
            compare_payload(payload, push, took, &name);
        }

        // The records agree too.
        for user in &users {
            let why = api.why(&id, user).await.expect(200);
            assert_eq!(why["certainty"], "recorded", "{name}");
            let of_user = |delivery: &&Value| delivery["user"] == user.as_str();
            let expected: Vec<_> = deliveries.iter().filter(of_user).cloned().collect();
            assert_eq!(list(&why["deliveries"]), expected, "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_knows_a_target_that_is_paused() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    providers.apns.close();

    let id = api.send(&message_to(ANN)).await;
    api.has_status(&id, "waiting").await;
    let preview = eventually("a paused target", async || {
        let preview = api.preview(&message_to(ANN)).await;
        Some(preview).filter(|preview| preview["counts"]["wait"] == 1)
    })
    .await;

    let device = &list(&preview["devices"])[0];
    assert_eq!(device["verdict"], "wait");
    assert_eq!(device["reason"]["code"], "provider_unreachable");
    let assumptions = preview["assumptions"].to_string();
    assert!(
        assumptions.contains("target_state_of_this_node"),
        "{assumptions}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn why_not_is_answered_for_each_user() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let to = json!({ "to": { "users": [ANN, BOB] } });
    let id = api.send(&with(message_to(ANN), to)).await;
    api.finished(&id).await;

    let ann = api.why(&id, ANN).await.expect(200);
    assert_eq!(ann["user"], ANN);
    assert_eq!(ann["status"], "accepted");
    assert_eq!(list(&ann["deliveries"])[0]["device"], "phone");
    let bob = api.why(&id, BOB).await.expect(200);
    assert_eq!(bob["status"], "failed");
    assert_eq!(bob["reason"]["code"], "no_device");
    let other = api.why(&id, "carol-user-marker").await.expect(200);
    assert_eq!(other["reason"]["code"], "not_a_recipient");

    let digit = if id.ends_with('0') { '1' } else { '0' };
    let unknown = format!("{}{digit}", &id[..id.len() - 1]);
    api.why(&unknown, ANN).await.refused(404, "not_found");
    let old = api.why("msg_00000000000000000000000000000000", ANN).await;
    let old = old.expect(200);
    assert_eq!(old["certainty"], "unknown", "it can have been deleted");
    assert_eq!(old["reason"]["code"], "records_deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_matches_real_sending_with_rules_and_every_reason_has_sentence() {
    let now = TimeZone::UTC.to_datetime(Timestamp::now());
    let hour = now.hour();
    let from = format!("{:02}:00", (hour + 23) % 24);
    let to = format!("{:02}:00", (hour + 2) % 24);

    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|app| {
            app.set("categories.orders", "name", "Orders")
                .set("categories.news", "name", "News")
                .set("categories.news", "default", "off")
                .set("categories.security", "name", "Security")
                .set("categories.security", "required", true)
                .set("quiet_hours", "from", from)
                .set("quiet_hours", "to", to)
                .set("quiet_hours", "then", "drop")
                .set(
                    "",
                    "limits",
                    json!([{ "name": "orders_hour", "category": "orders", "messages": 1, "per": "hour" }]),
                )
        })
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &with(ipad(1), json!({ "time_zone": "UTC" })))
        .await;
    api.register(
        BOB,
        "phone",
        &with(ipad(2), json!({ "time_zone": "Pacific/Auckland" })),
    )
    .await;

    let cases = [
        (
            "category_off",
            with(message_to(BOB), json!({ "category": "news" })),
        ),
        (
            "quiet_hours_dropped",
            with(message_to(ANN), json!({ "category": "orders" })),
        ),
        (
            "urgent_bypasses_quiet_hours",
            with(
                message_to(ANN),
                json!({ "category": "orders", "urgency": "urgent" }),
            ),
        ),
        (
            "first_orders_allowed",
            with(message_to(BOB), json!({ "category": "orders" })),
        ),
        (
            "second_orders_hits_limit",
            with(message_to(BOB), json!({ "category": "orders" })),
        ),
        ("no_device", message_to("carol-no-device")),
    ];

    for (label, request) in cases {
        let preview = api.preview(&request).await;
        let id = api.send(&request).await;
        let finished = api.finished(&id).await;
        let previewed = &list(&preview["devices"])[0];
        let delivery = only_delivery(&finished);
        compare(previewed, &delivery, label);
    }

    // Scheduled delay: preview reports `wait` + `scheduled` with sentence, and real delivery
    // records `waiting scheduled` with sentence before succeeding.
    let send_at = (Timestamp::now() + SignedDuration::from_secs(2)).to_string();
    let scheduled_req = with(
        message_to(BOB),
        json!({ "category": "security", "send_at": send_at, "expires_in": 60 }),
    );
    let preview = api.preview(&scheduled_req).await;
    let previewed = &list(&preview["devices"])[0];
    assert_eq!(previewed["verdict"], "wait");
    assert_eq!(previewed["reason"]["code"], "scheduled");
    assert!(!text(&previewed["reason"]["sentence"]).is_empty());

    let id = api.send(&scheduled_req).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    let delivery = only_delivery(&finished);
    assert!(
        steps(&delivery)
            .iter()
            .any(|step| step == "waiting scheduled"),
        "{delivery}"
    );
    let wait_entry = story(&delivery)
        .into_iter()
        .find(|entry| entry["reason"]["code"] == "scheduled")
        .unwrap();
    assert!(!text(&wait_entry["reason"]["sentence"]).is_empty());
}
