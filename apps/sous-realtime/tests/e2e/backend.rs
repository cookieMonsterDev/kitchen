//! A server that asks the backend of the app what clients may do.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{
    CONTENT_MARKER, Client, Server, ServerConfig, seconds_from_now, serve, start_what_ends_soon,
    token, wait_until,
};

const NAMESPACES: &str = "[default]
    subscribe = \"backend\"
    publish = \"backend\"
    [short]
    subscribe = \"backend\"
    backend_renews_subscriptions = true
    [server]";

/// The questions so far, each with its method.
type Questions = Arc<Mutex<Vec<(String, Value)>>>;

/// What the backend says to a question.
type Answers = fn(&str, &Value) -> Response;

/// What the server can ask about.
const EVERYTHING: [&str; 6] = [
    "connect",
    "refresh",
    "subscribe",
    "sub_refresh",
    "publish",
    "rpc",
];

/// Runs a server that asks this backend about everything.
async fn start(answers: Answers) -> (Server, Questions) {
    start_with(NAMESPACES, &EVERYTHING, answers).await
}

/// Runs a server that asks this backend about some of it.
async fn start_with(namespaces: &str, methods: &[&str], answers: Answers) -> (Server, Questions) {
    let questions = Questions::default();
    let answer = async move |State(questions): State<Questions>,
                             Path(method): Path<String>,
                             headers: HeaderMap,
                             Json(question): Json<Value>| {
        assert_eq!(headers["x-key"], CONTENT_MARKER);
        assert_eq!(headers["x-tenant"], "a");
        let answer = answers(&method, &question);
        questions.lock().unwrap().push((method, question));
        if answer.status() == StatusCode::ACCEPTED {
            sleep(Duration::from_millis(100)).await;
            return Json(json!({ "result": {} })).into_response();
        }
        answer
    };
    let router = Router::new().route("/{method}", axum::routing::post(answer));
    let backend = serve(router.with_state(Arc::clone(&questions))).await;
    let endpoints = methods.iter().map(|method| {
        format!(
            "[{method}]\nurl = \"{backend}/{method}\"\ntimeout = \"5s\"\n\
             forward_claimed_headers = [\"X-Tenant\"]\n\
             headers.X-Key = \"{CONTENT_MARKER}\"\n"
        )
    });
    let config = ServerConfig::new()
        .set("NAMESPACES", namespaces)
        .set("BACKEND", endpoints.collect::<String>())
        .set("ALLOW_ANONYMOUS", false);
    (config.start().await, questions)
}

/// The client is not heard until all are answered, but one client must not keep the backend busy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_few_questions_about_subscriptions_that_expire_go_out_at_once() {
    const COUNT: usize = 20;
    const AT_ONCE: usize = 8;
    /// The numbers of questions that were answered, that wait now, and that waited at most.
    #[derive(Default)]
    struct Load {
        answered: AtomicUsize,
        waiting: AtomicUsize,
        most_waiting: AtomicUsize,
    }
    let load = Arc::new(Load::default());
    let of_backend = Arc::clone(&load);
    let refresh = async move || {
        let waiting = of_backend.waiting.fetch_add(1, SeqCst) + 1;
        of_backend.most_waiting.fetch_max(waiting, SeqCst);
        while of_backend.most_waiting.load(SeqCst) < AT_ONCE {
            sleep(Duration::from_millis(5)).await;
        }
        // One more than allowed would come now.
        sleep(Duration::from_millis(50)).await;
        of_backend.waiting.fetch_sub(1, SeqCst);
        of_backend.answered.fetch_add(1, SeqCst);
        Json(json!({ "result": { "expire_at": seconds_from_now(100) } }))
    };
    let router = Router::new().route("/", axum::routing::post(refresh));
    let backend = serve(router).await;
    // Longer than the test waits, so that no question is given up and asked again.
    let endpoint = format!("[sub_refresh]\nurl = \"{backend}\"\ntimeout = \"30s\"\n");
    let namespaces = "[default]
        subscribe = \"everyone\"
        backend_renews_subscriptions = true";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.set("BACKEND", endpoint).start().await;
    // All in one command, so that they also expire together.
    let mut client = start_what_ends_soon(async |expire_at| {
        let subs = (0..COUNT).map(|number| {
            let grant = json!({ "expire_at": expire_at });
            (format!("news{number}"), grant)
        });
        let subs: serde_json::Map<_, _> = subs.collect();
        let mut client = Client::open(server.address()).await;
        let connect = json!({ "token": token(&json!({ "sub": "42", "subs": subs })) });
        client.try_result("connect", connect).await?;
        Ok(client)
    })
    .await;
    wait_until("all answered", async || load.answered.load(SeqCst) == COUNT).await;
    assert_eq!(load.most_waiting.load(SeqCst), AT_ONCE);
    client.subscribe("news").await;
}

fn connect() -> Value {
    json!({ "headers": { "x-tenant": "a" }, "data": { "password": CONTENT_MARKER } })
}

fn answer(answer: Value) -> Response {
    Json(answer).into_response()
}

/// Answers after a moment, during which the server does other things.
fn slow() -> Response {
    StatusCode::ACCEPTED.into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_decides_what_clients_may_do() {
    let (server, questions) = start(|method, question| match method {
        "connect" => answer(json!({ "result": {
            "user": "42", "info": "Ann", "data": { "theme": "dark" }, "channels": ["server:1"],
        } })),
        "subscribe" if question["channel"] == "news" => {
            answer(json!({ "result": { "info": "reader", "data": 1 } }))
        }
        "subscribe" if question["channel"] == "secret" => StatusCode::FORBIDDEN.into_response(),
        "subscribe" => {
            answer(json!({ "error": { "code": 1000, "message": "closed", "temporary": true } }))
        }
        "publish" if question["data"] == "bad" => {
            answer(json!({ "disconnect": { "code": 4500, "reason": "banned" } }))
        }
        "publish" => answer(json!({ "result": { "data": { "text": question["data"] } } })),
        "rpc" => answer(json!({ "result": { "data": [question["method"], question["data"]] } })),
        _ => StatusCode::NOT_FOUND.into_response(),
    })
    .await;
    let (mut client, result) = Client::connect_with(server.address(), connect()).await;
    assert_eq!(result["data"], json!({ "theme": "dark" }));
    assert_eq!(result["subs"], json!({ "server:1": {} }));

    let news = json!({ "channel": "news", "data": 7 });
    let subscribed = client.result("subscribe", news).await;
    assert_eq!(subscribed["data"], 1);
    let reply = client
        .call("subscribe", json!({ "channel": "other" }))
        .await;
    let error = json!({ "code": 1000, "message": "closed", "temporary": true });
    assert_eq!(reply["error"], error);
    let secret = json!({ "channel": "secret" });
    assert_eq!(client.error("subscribe", secret).await, 103);

    let publication = json!({ "channel": "news", "data": "hi" });
    client.result("publish", publication).await;
    let info = json!({
        "user": "42", "client": result["client"], "conn_info": "Ann", "chan_info": "reader",
    });
    let publication = json!({ "data": { "text": "hi" }, "info": info });
    assert_eq!(client.push().await["pub"], publication);
    let call = json!({ "method": "add", "data": [1, 2] });
    let answered = client.result("rpc", call).await;
    assert_eq!(answered["data"], json!(["add", [1, 2]]));

    let bad = json!({ "id": 9, "publish": { "channel": "news", "data": "bad" } });
    client.send(bad).await;
    assert_eq!(client.closed().await, (4500, "banned".to_owned()));

    let questions = questions.lock().unwrap();
    let methods: Vec<_> = questions
        .iter()
        .map(|(method, _)| method.as_str())
        .collect();
    let expected = [
        "connect",
        "subscribe",
        "subscribe",
        "subscribe",
        "publish",
        "rpc",
        "publish",
    ];
    assert_eq!(methods, expected);
    let question = json!({
        "client": result["client"], "transport": "websocket", "protocol": "json",
        "encoding": "json", "user": "42", "channel": "news", "data": 7,
    });
    assert_eq!(questions[1].1, question);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_are_answered_in_order_while_the_backend_thinks() {
    let (server, _) = start(|method, _| match method {
        "rpc" => answer(json!({ "result": { "data": 1 } })),
        _ => slow(),
    })
    .await;
    let mut client = Client::open(server.address()).await;
    let commands = [
        json!({ "id": 1, "connect": connect() }),
        json!({ "id": 2, "subscribe": { "channel": "news" } }),
        json!({ "id": 3, "publish": { "channel": "news", "data": 1 } }),
        json!({ "id": 4, "rpc": {} }),
        json!({ "id": 5, "unsubscribe": { "channel": "news" } }),
    ];
    // In one message, and then each in its own.
    let first = commands.each_ref().map(Value::to_string).join("\n");
    client.send_text(first).await;
    for command in &commands[1..] {
        client.send(command.clone()).await;
    }
    let mut answered = Vec::new();
    while answered.len() < 9 {
        // The publications have none.
        answered.extend(client.next().await["id"].as_u64());
    }
    assert_eq!(answered, [1, 2, 3, 4, 5, 2, 3, 4, 5]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_decides_how_long_clients_stay() {
    static STAYS: Mutex<bool> = Mutex::new(true);
    let (server, questions) = start(|method, _| {
        let soon = seconds_from_now(2);
        match method {
            "connect" => answer(json!({ "result": { "user": "42", "expire_at": soon } })),
            "subscribe" => answer(json!({ "result": { "expire_at": soon } })),
            "refresh" if *STAYS.lock().unwrap() => {
                answer(json!({ "result": { "expire_at": soon } }))
            }
            "sub_refresh" => answer(json!({ "result": { "expired": true } })),
            _ => answer(json!({ "result": { "expired": true } })),
        }
    })
    .await;
    let (mut client, result) = Client::connect_with(server.address(), connect()).await;
    // The client has nothing to refresh.
    assert_eq!(result["expires"], Value::Null, "{result}");
    client.subscribe("short:1").await;
    let push = client.push().await;
    let reason = json!({ "code": 2501, "reason": "subscription expired" });
    assert_eq!(push, json!({ "channel": "short:1", "unsubscribe": reason }));
    let has_been_refreshed = || {
        let questions = questions.lock().unwrap();
        questions
            .iter()
            .filter(|(method, _)| method == "refresh")
            .count()
            >= 2
    };
    while !has_been_refreshed() {
        sleep(Duration::from_millis(50)).await;
    }
    *STAYS.lock().unwrap() = false;
    assert_eq!(
        client.closed().await,
        (3005, "connection expired".to_owned())
    );
}

/// A client without a token cannot renew anything, and SDKs give up when they should.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_allowed_for_a_time_has_to_start_again() {
    let namespaces = "[default]\nsubscribe = \"backend\"";
    let (server, _) = start_with(namespaces, &["connect", "subscribe"], |method, _| {
        let mut result = json!({ "expire_at": seconds_from_now(2) });
        if method == "connect" {
            result = json!({ "user": "42", "expire_at": seconds_from_now(4) });
        }
        answer(json!({ "result": result }))
    })
    .await;
    // This one got a token since, so it has time to bring the next one.
    let (mut with_token, _) = Client::connect_with(server.address(), connect()).await;
    with_token.subscribe("news").await;
    // Time for both requests, but over before the other client has to go.
    let mut claims = json!({ "sub": "42", "exp": seconds_from_now(3) });
    let request = json!({ "token": token(&claims) });
    with_token.result("refresh", request).await;
    claims["channel"] = "news".into();
    let request = json!({ "channel": "news", "token": token(&claims) });
    with_token.result("sub_refresh", request).await;

    let (mut client, result) = Client::connect_with(server.address(), connect()).await;
    let start = Instant::now();
    assert_eq!(result["expires"], Value::Null, "{result}");
    let news = json!({ "channel": "news" });
    let result = client.result("subscribe", news.clone()).await;
    assert_eq!(result, json!({}));
    assert_eq!(client.push().await["unsubscribe"]["code"], 2501);
    client.result("subscribe", news).await;
    assert_eq!(client.closed().await.0, 3005);
    assert!(start.elapsed() < Duration::from_secs(6));
    server.publish("news", 1).await;
    assert_eq!(with_token.publication().await.1, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_that_is_down_ends_nothing() {
    let (server, questions) = start(|method, _| {
        let soon = seconds_from_now(2);
        match method {
            "connect" => answer(json!({ "result": { "user": "42", "expire_at": soon } })),
            "subscribe" => answer(json!({ "result": { "expire_at": soon } })),
            _ => StatusCode::BAD_GATEWAY.into_response(),
        }
    })
    .await;
    let (mut client, _) = Client::connect_with(server.address(), connect()).await;
    client.subscribe("short:1").await;
    let has_asked = |name: &str| {
        let questions = questions.lock().unwrap();
        questions.iter().any(|(method, _)| method == name)
    };
    while !has_asked("refresh") || !has_asked("sub_refresh") {
        sleep(Duration::from_millis(50)).await;
    }
    let reply = client.call("rpc", json!({})).await;
    let error = json!({ "code": 100, "message": "internal server error", "temporary": true });
    assert_eq!(reply["error"], error);
    server.publish("short:1", 1).await;
    assert_eq!(client.publication().await.0, "short:1");
}
