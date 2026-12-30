//! Who may do what, and how much of it.

use reqwest::Method;
use serde_json::{Value, json};

use crate::support::{
    ANN, BOB, Database, Providers, ServerConfig, WebhookReceiver, ipad, message_to, start_server,
    with,
};

const MESSAGES: &str = "/v1/apps/shop/messages";

async fn start_with_key(permissions: &[&str], options: &str) -> impl Sized + Keyed {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .api_key("limited", &["shop"], permissions, options)
        .start()
        .await;
    (server, receiver, providers, database)
}

/// Gives the client of the key `limited`.
trait Keyed {
    fn limited(&self) -> crate::support::Api;
}

impl<A, B, C> Keyed for (crate::support::Server, A, B, C) {
    fn limited(&self) -> crate::support::Api {
        self.0.api_of("limited")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_endpoint_needs_its_permission() {
    let user = format!("/v1/apps/shop/users/{ANN}");
    let device = format!("{user}/devices/phone");
    let id = "msg_00000000000000000000000000000000";
    let message = message_to(ANN);
    let batch = json!({ "messages": [message] });
    #[rustfmt::skip]
    let cases = [
        (Method::POST, MESSAGES.to_owned(), message.clone(), "messages:send"),
        (Method::POST, format!("{MESSAGES}/batch"), batch, "messages:send"),
        (Method::POST, format!("{MESSAGES}/preview"), message.clone(), "messages:send"),
        (Method::POST, format!("{MESSAGES}/{id}/cancel"), Value::Null, "messages:send"),
        (Method::GET, MESSAGES.to_owned(), Value::Null, "messages:read"),
        (Method::GET, format!("{MESSAGES}/{id}"), Value::Null, "messages:read"),
        (Method::GET, format!("{MESSAGES}/{id}/deliveries"), Value::Null, "messages:read"),
        (Method::GET, format!("{MESSAGES}/{id}/users/{ANN}"), Value::Null, "messages:read"),
        (Method::GET, user.clone(), Value::Null, "users:read"),
        (Method::GET, device.clone(), Value::Null, "users:read"),
        (Method::POST, format!("{user}/devices"), ipad(1), "users:write"),
        (Method::PUT, device.clone(), ipad(1), "users:write"),
        (Method::DELETE, device, Value::Null, "users:write"),
        (Method::DELETE, user, Value::Null, "users:erase"),
        (Method::GET, "/v1/event-batches".to_owned(), Value::Null, "events:read"),
        (Method::POST, format!("/v1/event-batches/{id}/redeliver"), Value::Null, "events:write"),
        (Method::GET, "/v1/apps/shop/providers".to_owned(), Value::Null, "providers:read"),
    ];
    let all: std::collections::BTreeSet<_> = cases.iter().map(|case| case.3).collect();

    for permission in &all {
        let others: Vec<_> = all
            .iter()
            .copied()
            .filter(|other| other != permission)
            .collect();
        let around = start_with_key(&others, "").await;
        let api = around.limited();
        for (method, path, body, needed) in &cases {
            let body = (!body.is_null()).then(|| body.to_string());
            let answer = api.call(method.clone(), path, &[], body).await;
            if needed == permission {
                let message = answer.refused(403, "forbidden");
                assert!(message.contains(permission), "{message}");
            } else {
                assert_ne!(answer.status, 403, "{method} {path} without {permission}");
                assert_ne!(answer.status, 401, "{method} {path}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_requests_have_a_code() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .app("other", providers.app())
        .start()
        .await;
    let api = server.api();

    for secret in ["", "unknown"] {
        let answer = server.api_with(secret).get(MESSAGES).await;
        assert_eq!(answer.header("www-authenticate"), "Bearer");
        answer.refused(401, "unauthorized");
    }
    // An app that is not there and one that the key may not use look the same.
    for app in ["other", "unknown"] {
        let answer = api.get(&format!("/v1/apps/{app}/messages")).await;
        answer.refused(404, "unknown_app");
    }
    api.get("/v1/unknown").await.refused(404, "not_found");
    let answer = api.put(MESSAGES, &json!({})).await;
    answer.refused(405, "method_not_allowed");

    let post = async |body: String| api.call(Method::POST, MESSAGES, &[], Some(body)).await;
    post("{".to_owned()).await.refused(400, "malformed_json");
    let huge = with(message_to(ANN), json!({ "text": "a".repeat(5 << 20) }));
    post(huge.to_string()).await.refused(413, "body_too_large");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_has_a_rate_of_requests() {
    let around = start_with_key(&["messages:read"], "requests_per_second = 2").await;
    let api = around.limited();

    let mut refused = Vec::new();
    for _ in 0..10 {
        let answer = api.get(MESSAGES).await;
        if answer.status == 429 {
            refused.push(answer);
        }
    }

    assert!(refused.len() >= 5, "{}", refused.len());
    for answer in refused {
        assert!(answer.header("retry-after").parse::<u32>().unwrap() >= 1);
        answer.refused(429, "rate_limited");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_request_learns_why_it_is_refused() {
    let around = start_with_key(&["messages:read"], "requests_per_second = 2").await;
    let api = around.limited();
    let large = with(message_to(ANN), json!({ "text": "a".repeat(3 << 20) })).to_string();

    let mut limited = 0;
    for _ in 0..20 {
        let body = Some(large.clone());
        let answer = api.call(Method::POST, MESSAGES, &[], body).await;
        if answer.status == 429 {
            assert!(answer.header("retry-after").parse::<u32>().unwrap() >= 1);
            limited += 1;
        } else {
            answer.refused(403, "forbidden");
        }
    }

    assert!((1..20).contains(&limited), "{limited}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_has_a_rate_of_recipients() {
    let around = start_with_key(&["messages:send"], "recipients_per_second = 10").await;
    let api = around.limited();
    let users: Vec<_> = (0..10).map(|number| format!("{ANN}-{number}")).collect();
    let message = with(message_to(ANN), json!({ "to": { "users": users } }));

    api.post(MESSAGES, &message).await.expect(202);
    let answer = api.post(MESSAGES, &message).await;
    answer.refused(429, "rate_limited");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_is_protected_from_too_many_messages() {
    let options = "messages_per_user_per_minute = 2";
    let around = start_with_key(&["messages:send"], options).await;
    let api = around.limited();
    for _ in 0..2 {
        api.post(MESSAGES, &message_to(ANN)).await.expect(202);
    }

    let to = json!({ "to": { "users": [ANN, BOB] } });
    let answer = api.post(MESSAGES, &with(message_to(ANN), to)).await;
    let message = answer.refused(429, "user_rate_limited");
    assert!(message.contains('1'), "it says how many: {message}");
    assert!(!message.contains(ANN), "but not who: {message}");
    // The request was refused as a whole, so it did not count for the other user.
    for _ in 0..2 {
        api.post(MESSAGES, &message_to(BOB)).await.expect(202);
    }
}

/// The backend did not get the answer. What it repeats is no second message for the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_request_gets_its_answer_at_the_limit() {
    let options = "messages_per_user_per_minute = 1";
    let around = start_with_key(&["messages:send"], options).await;
    let api = around.limited();
    let first = api.send_with_key("order-1", &message_to(ANN)).await;
    let first = first.expect(202);
    let repeated = api.send_with_key("order-1", &message_to(ANN)).await;
    assert_eq!(repeated.expect(200), first);
    let other = api.send_with_key("order-2", &message_to(ANN)).await;
    other.refused(429, "user_rate_limited");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probes_need_no_key() {
    let (_database, _providers, _receiver, server) = start_server().await;
    assert_eq!(server.status("/health/live").await, Some(200));
    assert_eq!(server.status("/health/ready").await, Some(200));
    assert!(server.healthcheck().success());
}
