//! Sending, reading and cancelling messages.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::{
    sim::behaviour::{Rule, Service},
    support::{
        ANN, Api, BOB, CONTENT_MARKER, Database, Providers, ServerConfig, WebhookReceiver, android,
        ipad, list, message_path, message_to, only_delivery, start_server, steps, text, time,
        unavailable, with,
    },
};

const MESSAGES: &str = "/v1/apps/shop/messages";
const BATCH: &str = "/v1/apps/shop/messages/batch";

/// Sends messages with these categories, one after the other, and waits for their ends.
async fn send_of_categories(api: &Api, categories: &[&str]) -> Vec<String> {
    let mut ids = Vec::new();
    for category in categories {
        let id = api
            .send(&with(message_to(ANN), json!({ "category": category })))
            .await;
        api.finished(&id).await;
        ids.push(id);
    }
    ids
}

fn ids(page: &Value) -> Vec<String> {
    let messages = list(&page["messages"]).iter();
    messages
        .map(|message| text(&message["id"]).to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_can_name_users_or_devices() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(ANN, "tablet", &ipad(2)).await;
    api.register(BOB, "phone", &ipad(3)).await;
    let device = |user: &str, device: &str| json!({ "user": user, "device": device });

    let cases = [
        (json!({ "user": ANN }), 1, 2),
        (json!({ "users": [ANN, BOB] }), 2, 3),
        (json!({ "device": device(ANN, "tablet") }), 1, 1),
        (
            json!({ "devices": [device(ANN, "phone"), device(BOB, "phone")] }),
            2,
            2,
        ),
    ];
    for (to, recipients, devices) in cases {
        let id = api.send(&with(message_to(ANN), json!({ "to": to }))).await;
        let finished = api.finished(&id).await;
        assert_eq!(finished["recipients"], recipients, "{to}");
        assert_eq!(finished["accepted"], devices, "{to}");
        assert_eq!(list(&finished["deliveries"]).len(), devices, "{to}");
        assert_eq!(providers.accepted_of(&id).len(), devices, "{to}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_tells_its_facts_but_never_its_content() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let changes = json!({ "category": "orders", "urgency": "low" });

    let id = api.send(&with(message_to(ANN), changes)).await;
    let message = api.finished(&id).await;

    assert!(id.starts_with("msg_"), "{id}");
    assert_eq!(message["id"], id.as_str());
    assert_eq!(message["app"], "shop");
    assert_eq!(message["status"], "accepted");
    assert_eq!(message["urgency"], "low");
    assert_eq!(message["category"], "orders");
    assert!(time(&message["finished_at"]) >= time(&message["created_at"]));
    assert_eq!(steps(&message), ["queued"]);
    assert_eq!(message["next_deliveries"], Value::Null);
    let message = message.to_string();
    assert!(!message.contains(CONTENT_MARKER), "{message}");
    for unknown in ["msg_00000000000000000000000000000000", "1"] {
        let answer = api.get(&message_path(unknown)).await;
        answer.refused(404, "not_found");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_without_a_device_are_told_at_once() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let delivery = api.deliver(&message_to(BOB)).await;
    assert_eq!(steps(&delivery), ["failed no_device"]);
    assert!(!text(&delivery["story"][0]["reason"]["remedy"]).is_empty());

    let to = json!({ "device": { "user": ANN, "device": "unknown" } });
    let id = api.send(&with(message_to(ANN), json!({ "to": to }))).await;
    assert_eq!(api.finished(&id).await["status"], "failed");

    // One that reaches somebody is accepted, and still names who it did not reach.
    let to = json!({ "users": [ANN, BOB] });
    let id = api.send(&with(message_to(ANN), json!({ "to": to }))).await;
    let message = api.finished(&id).await;
    assert_eq!(message["status"], "accepted");
    assert_eq!(
        (&message["accepted"], &message["failed"]),
        (&json!(1), &json!(1))
    );
    assert!(
        receiver.events("message.accepted").is_empty(),
        "nobody asked for it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_is_accepted_or_refused_as_a_whole() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let right = message_to(ANN);
    let wrong = with(right.clone(), json!({ "urgency": "very" }));
    let batch = json!({ "messages": [right.clone(), wrong] });
    let refused = api.post(BATCH, &batch).await;
    let message = refused.refused(422, "invalid_request");
    assert!(
        message.contains('1'),
        "it names the second message: {message}"
    );
    let page = api.get(MESSAGES).await.expect(200);
    assert!(ids(&page).is_empty());

    let categories = ["a", "b", "c"];
    let messages = categories.map(|name| with(right.clone(), json!({ "category": name })));
    let accepted = api.post(BATCH, &json!({ "messages": messages })).await;
    let accepted = accepted.expect(202);
    assert_eq!(ids(&accepted).len(), 3);
    for (id, category) in ids(&accepted).iter().zip(categories) {
        assert_eq!(api.finished(id).await["category"], category);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_messages_are_refused_with_a_reason() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    let users: Vec<_> = (0..1001).map(|number| format!("{ANN}-{number}")).collect();
    let data: serde_json::Map<_, _> = (0..101)
        .map(|number| (format!("a{number}"), json!("")))
        .collect();
    let two_targets = json!({ "user": ANN, "users": [BOB] });
    let without_content = json!({ "title": null, "text": null });

    let cases = [
        (json!({ "to": null }), "invalid_request"),
        (json!({ "to": {} }), "invalid_request"),
        (json!({ "to": two_targets }), "invalid_request"),
        (json!({ "to": { "users": [] } }), "invalid_request"),
        (json!({ "to": { "user": "" } }), "invalid_request"),
        (json!({ "to": { "users": users } }), "too_many_recipients"),
        (without_content, "invalid_request"),
        (json!({ "urgency": "high" }), "invalid_request"),
        (json!({ "expires_in": -1 }), "invalid_request"),
        (json!({ "expires_in": 2_419_201 }), "invalid_request"),
        (json!({ "link": "no address" }), "invalid_request"),
        (json!({ "unknown": true }), "invalid_request"),
        // Belongs to a later version.
        (
            json!({ "send_at": "2030-01-01T00:00:00Z" }),
            "invalid_request",
        ),
        (json!({ "data": data }), "invalid_request"),
        (json!({ "data": { "count": 1 } }), "invalid_request"),
        (json!({ "data": { "aps": "a" } }), "invalid_request"),
        (json!({ "data": { "from": "a" } }), "invalid_request"),
        (json!({ "data": { "gcm.id": "a" } }), "invalid_request"),
        (json!({ "data": { "google_id": "a" } }), "invalid_request"),
        (json!({ "data": { "sous_push": "a" } }), "invalid_request"),
        (json!({ "text": "a".repeat(5000) }), "payload_too_large"),
    ];
    for (changes, code) in cases {
        let answer = api
            .post(MESSAGES, &with(message_to(ANN), changes.clone()))
            .await;
        assert_eq!(answer.status, 422, "{changes}: {}", answer.body);
        assert_eq!(
            answer.body["error"]["code"], code,
            "{changes}: {}",
            answer.body
        );
    }

    let many = vec![message_to(ANN); 1001];
    let answer = api.post(BATCH, &json!({ "messages": many })).await;
    assert_eq!(answer.status, 422);
    let answer = api.post(BATCH, &json!({ "messages": [] })).await;
    answer.refused(422, "invalid_request");
}

/// The limit is about the bytes that arrive at the provider, and a request that passes here must pass
/// there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_longest_message_that_is_accepted_arrives() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "iphone", &ipad(1)).await;
    api.register(ANN, "android", &android(1)).await;
    api.register(ANN, "browser", &providers.browser(1)).await;
    let message = |bytes: usize| {
        let text = json!({ "title": "Title", "text": "\u{e9}".repeat(bytes / 2) });
        with(message_to(ANN), text)
    };

    let (mut accepted, mut refused) = (3000, 4200);
    while refused - accepted > 2 {
        let middle = (accepted + refused) / 2 / 2 * 2;
        let answer = api
            .post("/v1/apps/shop/messages/preview", &message(middle))
            .await;
        match answer.status {
            200 => accepted = middle,
            _ => {
                let message = answer.refused(422, "payload_too_large");
                assert!(
                    message.contains("40") || message.contains("39"),
                    "{message}"
                );
                refused = middle;
            }
        }
    }

    let id = api.send(&message(accepted)).await;
    assert_eq!(api.finished(&id).await["accepted"], 3, "{accepted} bytes");
    let answer = api.post(MESSAGES, &message(refused)).await;
    answer.refused(422, "payload_too_large");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_request_sends_nothing_twice() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let message = message_to(ANN);

    let first = api.send_with_key("order-1", &message).await.expect(202);
    let id = text(&first["id"]);
    api.finished(id).await;
    let repeated = api.send_with_key("order-1", &message).await.expect(200);
    assert_eq!(repeated, first);
    let other = with(message.clone(), json!({ "title": "Another" }));
    let answer = api.send_with_key("order-1", &other).await;
    answer.refused(409, "idempotency_conflict");
    api.send_with_key("order-2", &message).await.expect(202);
    for key in ["", &"a".repeat(256), "order 1"] {
        let answer = api.send_with_key(key, &message).await;
        assert_eq!(answer.status, 422, "{key:?}");
    }

    // Many at once are the same as one after the other.
    let answers =
        futures_util::future::join_all((0..20).map(|_| api.send_with_key("order-3", &message)))
            .await;
    let new = answers.iter().filter(|answer| answer.status == 202);
    assert_eq!(new.count(), 1);
    let ids: BTreeSet<_> = answers
        .iter()
        .map(|answer| text(&answer.body["id"]))
        .collect();
    assert_eq!(ids.len(), 1);
    providers.wait_for(Service::Apns, 3).await;
    assert_eq!(providers.repeats(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_have_filters_and_pages() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    let mut sent = send_of_categories(&api, &["a", "b", "a", "b", "a"]).await;
    let to_bob = api
        .send(&with(message_to(BOB), json!({ "category": "a" })))
        .await;
    api.finished(&to_bob).await;
    sent.push(to_bob.clone());
    sent.reverse();

    let page = api.get(MESSAGES).await.expect(200);
    assert_eq!(ids(&page), sent, "the newest one is first");
    assert_eq!(page["next_cursor"], Value::Null);

    let mut found = Vec::new();
    let mut path = format!("{MESSAGES}?limit=2");
    loop {
        let page = api.get(&path).await.expect(200);
        assert!(ids(&page).len() <= 2);
        found.extend(ids(&page));
        match page["next_cursor"].as_str() {
            Some(cursor) => path = format!("{MESSAGES}?limit=2&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(found, sent);

    let count = async |query: &str| {
        let page = api.get(&format!("{MESSAGES}?{query}")).await.expect(200);
        ids(&page).len()
    };
    assert_eq!(count("category=b").await, 2);
    assert_eq!(count("status=failed").await, 1);
    assert_eq!(count("status=accepted&category=a").await, 3);
    assert_eq!(count(&format!("user={BOB}")).await, 1);
    assert_eq!(count("from=2020-01-01T00:00:00Z").await, 6);
    assert_eq!(count("to=2020-01-01T00:00:00Z").await, 0);

    for query in ["cursor=unknown", "cursor=%00"] {
        let answer = api.get(&format!("{MESSAGES}?{query}")).await;
        answer.refused(400, "invalid_cursor");
    }
    for query in [
        "limit=0",
        "limit=101",
        "status=unknown",
        "from=yesterday",
        "sort=id",
    ] {
        let answer = api.get(&format!("{MESSAGES}?{query}")).await;
        answer.refused(422, "invalid_request");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_many_has_pages_of_deliveries() {
    const USERS: usize = 250;
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();
    let users: Vec<_> = (0..USERS)
        .map(|number| format!("{ANN}-{number:03}"))
        .collect();
    for (number, user) in users.iter().enumerate() {
        api.register(user, "phone", &ipad(number as u32)).await;
    }

    let id = api
        .send(&with(message_to(ANN), json!({ "to": { "users": users } })))
        .await;
    let message = api.finished(&id).await;
    assert_eq!(message["accepted"], USERS);
    assert_eq!(list(&message["deliveries"]).len(), 100);

    let mut found = Vec::new();
    let base = format!("{}/deliveries?limit=100", message_path(&id));
    let mut path = base.clone();
    loop {
        let page = api.get(&path).await.expect(200);
        let deliveries = list(&page["deliveries"]).iter();
        found.extend(deliveries.map(|delivery| text(&delivery["user"]).to_owned()));
        match page["next_cursor"].as_str() {
            Some(cursor) => path = format!("{base}&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(found, users, "they are sorted by user");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_waits_can_be_cancelled() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(BOB, "phone", &ipad(2)).await;
    let device = crate::support::apns_token(2);
    providers.follow([Rule::answer(Service::Apns, unavailable()).device(device)]);

    let to = json!({ "to": { "users": [ANN, BOB] } });
    let id = api.send(&with(message_to(ANN), to)).await;
    api.has_status(&id, "waiting").await;
    let cancelled = api.cancel(&id).await.expect(200);
    assert_eq!(cancelled["id"], id.as_str());
    assert_eq!(
        (&cancelled["cancelled"], &cancelled["not_cancelled"]),
        (&json!(1), &json!(1))
    );

    let message = api.finished(&id).await;
    assert_eq!(message["status"], "accepted", "one device had it already");
    assert_eq!(
        (&message["accepted"], &message["stopped"]),
        (&json!(1), &json!(1))
    );
    api.cancel(&id).await.refused(409, "already_finished");
    let unknown = api.cancel("msg_00000000000000000000000000000000").await;
    unknown.refused(404, "not_found");

    let id = api.send(&message_to(BOB)).await;
    let waiting = api.has_status(&id, "waiting").await;
    assert_eq!(only_delivery(&waiting)["provider"], "apns");
    api.cancel(&id).await.expect(200);
    let message = api.finished(&id).await;
    assert_eq!(message["status"], "cancelled");
    assert_eq!(only_delivery(&message)["provider"], "apns");
    let last = steps(&only_delivery(&message)).pop();
    assert_eq!(last.as_deref(), Some("cancelled cancelled_by_request"));
    let event = receiver.event_of(&id, "message.cancelled").await;
    assert_eq!(event["reason"], "cancelled_by_request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_message_replaces_one_that_waits() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    providers.follow([Rule::answer(Service::Apns, unavailable()).times(1)]);
    let message = with(message_to(ANN), json!({ "replace_key": "chat-1" }));

    let older = api.send(&message).await;
    api.has_status(&older, "waiting").await;
    let newer = api.send(&message).await;

    assert_eq!(api.finished(&newer).await["status"], "accepted");
    let older_end = api.finished(&older).await;
    assert_eq!(older_end["status"], "replaced");
    assert_eq!(only_delivery(&older_end)["provider"], "apns");
    let last = steps(&only_delivery(&older_end)).pop();
    assert_eq!(last.as_deref(), Some("replaced replaced_by_newer"));
    receiver.event_of(&older, "message.replaced").await;
    assert_eq!(providers.accepted(Service::Apns).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn categories_are_checked_when_the_app_lists_them() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .shop(|shop| shop.set("categories.orders", "name", "Orders"))
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let known = with(message_to(ANN), json!({ "category": "orders" }));
    assert_eq!(api.deliver(&known).await["status"], "accepted");
    let unknown = with(message_to(ANN), json!({ "category": "news" }));
    let answer = api.post(MESSAGES, &unknown).await;
    answer.refused(422, "unknown_category");
}
