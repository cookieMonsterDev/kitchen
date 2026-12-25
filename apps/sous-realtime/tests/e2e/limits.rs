//! What the server allows each client, and what happens beyond that.

use std::time::{Duration, Instant};

use axum::{Json, Router, routing::post};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{Client, ServerConfig, StreamClient, serve, wait_until};

/// The codes of the errors in the replies to a number of commands that are sent at once, and the
/// code with which the server closes the connection, if it does.
async fn flood(client: &mut Client, count: usize) -> (Vec<u64>, Option<u16>) {
    let first_id = 1000;
    let commands = (0..count).map(|number| {
        let command = json!({ "id": first_id + number, "publish": { "channel": "a", "data": 1 } });
        command.to_string()
    });
    let commands: Vec<_> = commands.collect();
    client.send_text(commands.join("\n")).await;
    let mut codes = Vec::new();
    while codes.len() < count {
        match client.next_or_closed().await {
            Ok(reply) => codes.push(reply["error"]["code"].as_u64().unwrap_or_default()),
            Err((code, _)) => return (codes, Some(code)),
        }
    }
    (codes, None)
}

/// The most commands that are accepted from this moment on with a limit of 100 per second. Some
/// more are allowed while the others are handled.
fn most_since(start: Instant) -> usize {
    101 + (start.elapsed().as_secs_f64() * 100.0) as usize
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_may_send_a_number_of_commands_per_second() {
    let config = ServerConfig::new().set("MAX_COMMANDS_PER_SECOND", 100);
    let server = config.start().await;
    let mut client = Client::connect(server.address()).await;
    let start = Instant::now();
    let (codes, end) = flood(&mut client, 150).await;
    assert_eq!(end, None);
    let accepted = codes.iter().filter(|code| **code != 111).count();
    let most = most_since(start);
    assert!((99..=most).contains(&accepted), "{accepted} of {most}");
    assert_eq!(codes[..90], [0; 90]);
    client
        .result("unsubscribe", json!({ "channel": "a" }))
        .await;

    sleep(Duration::from_millis(1600)).await;
    assert_eq!(flood(&mut client, 90).await, (vec![0; 90], None));
    // This one does not listen, and has as many refusals as commands are accepted at once.
    let start = Instant::now();
    let (codes, end) = flood(&mut client, 1000).await;
    assert_eq!(end, Some(3013));
    let most = 100 + most_since(start);
    assert!(codes.len() <= most, "{} of {most}", codes.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_connections_of_a_user_share_a_limit() {
    let config = ServerConfig::new()
        .on_one_node()
        .set("MAX_USER_COMMANDS_PER_SECOND", 100);
    let server = config.start().await;
    let mut other = Client::connect_as(server.address(), "7").await;
    let mut clients = Vec::new();
    for _ in 0..3 {
        clients.push(Client::connect_as(server.address(), "42").await);
    }
    let start = Instant::now();
    let results = join_all(clients.iter_mut().map(|client| flood(client, 60))).await;
    let most = most_since(start);
    let codes: Vec<_> = results.iter().flat_map(|(codes, _)| codes).collect();
    let accepted = codes.iter().filter(|code| ***code == 0).count();
    assert!((95..=most).contains(&accepted), "{accepted} of {most}");
    assert_eq!(flood(&mut other, 60).await, (vec![0; 60], None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limits_the_number_of_connections() {
    let config = ServerConfig::new().on_one_node().set("MAX_CONNECTIONS", 3);
    let server = config.set("MAX_CONNECTIONS_PER_USER", 2).start().await;
    let first = Client::connect_as(server.address(), "42").await;
    let _second = Client::connect_as(server.address(), "42").await;
    let connect = |user: &str| {
        let token = crate::support::token(&json!({ "sub": user }));
        json!({ "id": 1, "connect": { "token": token } })
    };
    let mut third = Client::open(server.address()).await;
    third.send(connect("42")).await;
    let reason = (3504, "connection limit".to_owned());
    assert_eq!(third.closed().await, reason);
    drop(third);
    // A place that is free again can be taken.
    let has_free_place = async || {
        let info = server.result("info", json!({})).await;
        info["nodes"][0]["num_clients"] == 2
    };
    wait_until("a free place", has_free_place).await;

    let _other = Client::connect_as(server.address(), "7").await;
    let url = format!("http://{}/connection/http_stream", server.address());
    let request = reqwest::Client::new().post(url);
    let response = request.body(connect("8").to_string()).send().await;
    assert_eq!(response.unwrap().status(), 503);
    drop(first);
    wait_until("a free place", has_free_place).await;
    Client::connect_as(server.address(), "42").await;
}

/// Who comes when too many others connect is told soon to come back later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn few_clients_connect_at_the_same_time() {
    let router = Router::new().route(
        "/connect",
        post(async || {
            sleep(Duration::from_millis(1300)).await;
            Json(json!({ "result": { "user": "42" } }))
        }),
    );
    let backend = serve(router).await;
    let endpoint = format!("[connect]\nurl = \"{backend}/connect\"\ntimeout = \"9s\"");
    let config = ServerConfig::new().on_one_node().set("BACKEND", endpoint);
    let server = config.set("MAX_CONNECTS_IN_PROGRESS", 2).start().await;
    let connect = async || {
        let start = Instant::now();
        let mut client = Client::open(server.address()).await;
        client.send(json!({ "id": 1, "connect": {} })).await;
        let result = client.next_or_closed().await;
        let is_connected = result.map_err(|(code, _)| assert_eq!(code, 3013)).is_ok();
        (is_connected, start.elapsed())
    };
    let results = join_all((0..12).map(|_| connect())).await;
    // Two at a time, at the start and after each 1.3 seconds, for 3 seconds.
    let connected = results.iter().filter(|(is_connected, _)| *is_connected);
    assert_eq!(connected.count(), 6, "{results:?}");
    let slowest = results.iter().map(|(_, time)| *time).max().unwrap();
    assert!(slowest < Duration::from_secs(5), "{results:?}");
}

/// The other nodes would otherwise get all clients of this one at the same moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_leave_a_server_that_stops_one_after_the_other() {
    let config = ServerConfig::new()
        .on_one_node()
        .set("SHUTDOWN_TIMEOUT_SECONDS", 2);
    let server = config.start().await;
    let mut clients = Vec::new();
    for _ in 0..60 {
        clients.push(Client::connect(server.address()).await);
    }
    clients[59].subscribe("news").await;
    let start = Instant::now();
    server.request_stop();
    let closed = clients.iter_mut().map(async |client| {
        let reason = client.closed().await;
        assert_eq!(reason, (3001, "shutdown".to_owned()));
        start.elapsed().as_secs_f64()
    });
    let mut times = join_all(closed).await;
    times.sort_by(f64::total_cmp);
    assert!((0.3..0.7).contains(&times[30]), "{times:?}");
    assert!((0.7..1.3).contains(&times[59]), "{times:?}");
    drop(clients);
    assert!(server.stop() < Duration::from_secs(2));
}

/// As soon as the server stops to accept connections, they can no longer send.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_without_websocket_leave_first() {
    let config = ServerConfig::new().set("SHUTDOWN_TIMEOUT_SECONDS", 4);
    let server = config.set("WORKERS", 1).start().await;
    let mut clients = Vec::new();
    for _ in 0..20 {
        clients.push(Client::connect(server.address()).await);
    }
    let mut streams = Vec::new();
    for is_sse in [false, true] {
        streams.push(StreamClient::connect(server.address(), is_sse).await);
    }
    let start = Instant::now();
    server.request_stop();
    let closed = clients.iter_mut().map(async |client| {
        client.closed().await;
        start.elapsed()
    });
    let ended = streams.iter_mut().map(async |client| {
        let push = client.next().await;
        assert_eq!(push["push"]["disconnect"]["code"], 3001);
        start.elapsed()
    });
    let (mut closed, ended) = tokio::join!(join_all(closed), join_all(ended));
    closed.sort();
    // One goes every 50 ms.
    assert!(
        ended.iter().all(|time| *time < closed[3]),
        "{ended:?} {closed:?}"
    );
}

/// The limit of what may wait for a client is for one reply, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_does_not_get_larger_than_what_may_wait() {
    let namespaces = "[default]
        subscribe = \"users\"
        read_history = \"users\"
        history_size = 10
        history_ttl = \"60s\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.set("MAX_WAITING_BYTES", 100_000).start().await;
    let everything = json!({ "channel": "news", "limit": -1 });
    let count = |result: &Value| result["publications"].as_array().map(Vec::len);
    // What belongs to the messages counts too.
    let tags = json!({ "tag": "a".repeat(15_000) });
    for _ in 0..5 {
        let publication = json!({ "channel": "news", "data": "a".repeat(15_000), "tags": tags });
        server.result("publish", publication).await;
    }
    let history = server.result("history", everything.clone()).await;
    assert_eq!(count(&history), Some(5));

    let mut client = Client::connect_as(server.address(), "42").await;
    let result = client.result("history", everything).await;
    assert_eq!(count(&result), Some(3));
    // It asks for the rest with the position of the last one.
    let since = json!({ "offset": 3, "epoch": history["epoch"] });
    let rest = json!({ "channel": "news", "limit": -1, "since": since });
    assert_eq!(count(&client.result("history", rest).await), Some(2));

    for (offset, is_recovered) in [(1, false), (2, true)] {
        let mut client = Client::connect_as(server.address(), "42").await;
        let request = json!({
            "channel": "news",
            "recover": true, "offset": offset, "epoch": history["epoch"],
        });
        let result = client.result("subscribe", request).await;
        assert_eq!(result["recovered"] == true, is_recovered, "{offset}");
        assert_eq!(count(&result), is_recovered.then_some(3));
    }
}

/// Many HTTP servers refuse them, and the backend could then not end the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_cannot_send_many_or_large_headers_for_the_backend() {
    let server = ServerConfig::new().start().await;
    let headers = |count: usize, len: usize| -> Value {
        let headers = (0..count).map(|number| (format!("x-{number}"), "a".repeat(len).into()));
        headers.collect::<serde_json::Map<_, _>>().into()
    };
    for (headers, is_allowed) in [
        (headers(1, 6000), true),
        (headers(1, 6200), false),
        (headers(50, 1), true),
        (headers(51, 1), false),
    ] {
        let mut client = Client::open(server.address()).await;
        client
            .send(json!({ "id": 1, "connect": { "headers": headers } }))
            .await;
        match client.next_or_closed().await {
            Ok(reply) => assert!(is_allowed && reply["connect"].is_object(), "{reply}"),
            Err((code, _)) => assert!(!is_allowed && code == 3501, "{code}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_does_not_read_does_not_hold_up_others() {
    let config = ServerConfig::new().set("MAX_WAITING_BYTES", 100_000);
    let server = config.set("WORKERS", 1).start().await;
    let mut slow = Client::connect(server.address()).await;
    slow.subscribe("news").await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    let data = Value::from("a".repeat(50_000));
    let mut count = 0;
    // The server does not wait long until a client that it gave up reads the reason.
    while server.count_subscribers("news").await == 2 {
        assert!(count < 1000, "nobody was too slow");
        server.publish("news", data.clone()).await;
        assert_eq!(client.publication().await.1, data);
        count += 1;
    }
    assert_eq!(slow.closed().await, (3008, "slow".to_owned()));
}
