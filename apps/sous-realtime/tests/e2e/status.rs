//! The statuses of users, and who learns about them.

use std::time::{Duration, Instant};

use axum::{Json, Router, routing::post};
use serde_json::{Value, json};

use crate::support::{Client, Server, ServerConfig, seconds_from_now, serve, token, wait_until};

/// The names are those of an app with machines.
fn config() -> ServerConfig {
    ServerConfig::new()
        .set("STATUSES", "ready,busy,charging")
        .set("STATUS_OFFLINE_DELAY_SECONDS", 1)
}

async fn open_server() -> Server {
    config().set("WATCH_STATUSES", "everyone").start().await
}

fn watch(ids: &[&str]) -> Value {
    json!({ "channel": "status", "data": { "ids": ids } })
}

/// A client that watches the robot, and its status now.
async fn watcher(server: &Server) -> (Client, Value) {
    let mut client = Client::connect(server.address()).await;
    let mut result = client.result("subscribe", watch(&["robot"])).await;
    (client, result["data"]["robot"].take())
}

/// What the watcher learns next about the robot.
async fn news(watcher: &mut Client) -> Value {
    let (channel, mut data) = watcher.publication().await;
    assert_eq!(channel, "status");
    assert_eq!(data.as_object().unwrap().len(), 1, "{data}");
    data["robot"].take()
}

/// Waits for longer than the status of a connection that has ended counts.
async fn hears_nothing(watcher: &mut Client) {
    let sleep = tokio::time::sleep(Duration::from_millis(1300));
    tokio::select! {
        news = watcher.publication() => panic!("{news:?}"),
        () = sleep => {}
    }
}

async fn set(client: &mut Client, status: &str) -> Result<Value, u64> {
    client.rpc("status:set", json!({ "status": status })).await
}

/// Checks that somebody was active just now, and returns the rest of the status.
#[track_caller]
fn without_time(mut status: Value) -> Value {
    let Some(time) = status.as_object_mut().unwrap().remove("last_active") else {
        panic!("nobody was active before: {status}");
    };
    let expected = seconds_from_now(-10)..=seconds_from_now(0);
    assert!(expected.contains(&time.as_i64().unwrap()), "{time}");
    status
}

fn offline() -> Value {
    json!({ "status": "offline" })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchers_learn_the_status_from_all_connections() {
    let server = open_server().await;
    let (mut early, status) = watcher(&server).await;
    assert_eq!(status, offline());
    let connect = || Client::connect_as(server.address(), "robot");
    let ready = json!({ "status": "ready" });
    let busy = json!({ "status": "busy" });

    let mut first = connect().await;
    assert_eq!(news(&mut early).await, ready);
    set(&mut first, "busy").await.unwrap();
    assert_eq!(without_time(news(&mut early).await), busy);
    // One of the connections is ready, so the robot is.
    let mut second = connect().await;
    set(&mut second, "ready").await.unwrap();
    assert_eq!(news(&mut early).await, ready);
    let (mut late, status) = watcher(&server).await;
    assert_eq!(status, ready);
    // One of them reconnects, and others do not notice it.
    drop(second);
    let second = connect().await;
    hears_nothing(&mut early).await;
    drop(second);
    for watcher in [&mut early, &mut late] {
        assert_eq!(without_time(news(watcher).await), busy);
    }

    // The app can ask for many at once.
    let request = json!({ "ids": ["robot", "unknown"] });
    let mut result = server.result("status", request).await;
    let statuses = &mut result["statuses"];
    assert_eq!(without_time(statuses["robot"].take()), busy);
    assert_eq!(statuses["unknown"], offline());

    drop(first);
    let mut third = connect().await;
    hears_nothing(&mut early).await;
    set(&mut third, "ready").await.unwrap();
    assert_eq!(news(&mut early).await, ready);
    let left = Instant::now();
    drop(third);
    assert_eq!(without_time(news(&mut early).await), offline());
    assert!(left.elapsed() >= Duration::from_secs(1));
    let (mut last, mut status) = watcher(&server).await;
    if status == ready {
        // The node has not heard of it yet, but the watcher must.
        status = news(&mut last).await;
    }
    assert_eq!(without_time(status), offline());
}

/// The backend gets the last active time only while it is not now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_is_active_again_has_no_last_active_time() {
    let server = open_server().await;
    let (mut watcher, _) = watcher(&server).await;
    let mut robot = Client::connect_as(server.address(), "robot").await;
    news(&mut watcher).await;
    for status in ["busy", "ready"] {
        set(&mut robot, status).await.unwrap();
        assert_eq!(news(&mut watcher).await["status"], status);
    }
    let result = server.result("status", json!({ "ids": ["robot"] })).await;
    assert_eq!(result["statuses"]["robot"], json!({ "status": "ready" }));
}

/// It does not matter which connection has it, or on which node that is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_that_comes_first_in_the_list_counts() {
    let server = open_server().await;
    let mut devices = [
        Client::connect_as(server.address(), "robot").await,
        Client::connect_as(server.address(), "robot").await,
    ];
    for device in &mut devices {
        set(device, "charging").await.unwrap();
    }
    let is_charging = async || {
        let result = server.result("status", json!({ "ids": ["robot"] })).await;
        result["statuses"]["robot"]["status"] == "charging"
    };
    wait_until("the robot is charging", is_charging).await;
    let (mut watcher, _) = watcher(&server).await;
    for (device, status, expected) in [
        (0, "busy", Some("busy")),
        (1, "ready", Some("ready")),
        (0, "charging", None),
        (0, "ready", None),
        (1, "charging", None),
        (0, "busy", Some("busy")),
    ] {
        set(&mut devices[device], status).await.unwrap();
        match expected {
            Some(expected) => assert_eq!(news(&mut watcher).await["status"], expected),
            None => hears_nothing(&mut watcher).await,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_is_not_let_in_is_not_there() {
    let server = open_server().await;
    let (mut watcher, _) = watcher(&server).await;
    let claims = json!({ "sub": "robot", "subs": { "news": { "expire_at": 1 } } });
    let mut client = Client::open(server.address()).await;
    let connect = json!({ "token": token(&claims) });
    assert_eq!(client.error("connect", connect).await, 109);
    drop(client);
    hears_nothing(&mut watcher).await;
    let status = server.result("status", json!({ "ids": ["robot"] })).await;
    assert_eq!(status["statuses"]["robot"], offline());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_learns_about_a_hidden_user() {
    let server = open_server().await;
    let (mut watcher, _) = watcher(&server).await;
    let with_token = |hidden| {
        let claims = json!({ "sub": "robot", "hidden": hidden });
        json!({ "token": token(&claims) })
    };
    let (mut robot, _) = Client::connect_with(server.address(), with_token(true)).await;
    set(&mut robot, "busy").await.unwrap();
    // The app knows it anyway, after a moment when it asks another node.
    let status = async || {
        let request = json!({ "ids": ["robot"] });
        server.result("status", request).await["statuses"]["robot"].take()
    };
    wait_until("busy", async || status().await["status"] == "busy").await;
    let expected = json!({ "status": "busy", "hidden": true });
    assert_eq!(without_time(status().await), expected);

    let update = |hidden| json!({ "id": "robot", "hidden": hidden });
    server.result("status_update", update(false)).await;
    let status = without_time(news(&mut watcher).await);
    assert_eq!(status, json!({ "status": "busy" }));
    server.result("status_update", update(true)).await;
    // It looks as if the robot had gone.
    assert_eq!(without_time(news(&mut watcher).await), offline());

    // Who connects may have a token from before that, and only a new one can say something else.
    let _second = Client::connect_with(server.address(), with_token(false)).await;
    hears_nothing(&mut watcher).await;
    for (hidden, status) in [(false, "busy"), (true, "offline")] {
        robot.result("refresh", with_token(hidden)).await;
        let news = without_time(news(&mut watcher).await);
        assert_eq!(news, json!({ "status": status }));
    }

    for request in [
        json!({ "id": "robot" }),
        json!({ "id": "", "hidden": true }),
    ] {
        let answer = server.call("status_update", request).await;
        assert_eq!(answer["error"]["code"], 107, "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_names_whom_a_client_may_watch() {
    let server = config().set("MAX_WATCHED_STATUSES", 2).start().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    assert_eq!(client.error("subscribe", watch(&["a"])).await, 103);
    let token_for = |ids: &[&str]| {
        let claims = json!({
            "sub": "42", "channel": "status", "ids": ids, "exp": seconds_from_now(100),
        });
        token(&claims)
    };
    let with_token = |ids: &[&str], data: Value| json!({ "channel": "status", "token": token_for(ids), "data": data });
    for (allowed, asked, expected) in [
        (&["a", "b"][..], json!(null), &["a", "b"][..]),
        (&["a", "b", "c"], json!({ "ids": ["b", "x"] }), &["b"]),
        (&["a"], json!({ "ids": [] }), &[]),
        (&[], json!(null), &[]),
    ] {
        let mut request = with_token(allowed, asked);
        if request["data"].is_null() {
            request.as_object_mut().unwrap().remove("data");
        }
        let result = client.result("subscribe", request).await;
        let ids: Vec<_> = result["data"].as_object().unwrap().keys().collect();
        assert_eq!(ids, expected);
        let status = json!({ "channel": "status" });
        client.result("unsubscribe", status).await;
    }
    let too_many = with_token(&["a", "b", "c"], json!({ "ids": ["a", "b", "c"] }));
    assert_eq!(client.error("subscribe", too_many).await, 106);
    let malformed = with_token(&["a"], json!({ "ids": "a" }));
    assert_eq!(client.error("subscribe", malformed).await, 107);

    // A new token can take somebody away. The client then subscribes again.
    client
        .result("subscribe", with_token(&["a", "b"], json!({})))
        .await;
    let refresh = |ids| json!({ "channel": "status", "token": token_for(ids) });
    client.result("sub_refresh", refresh(&["b", "a"])).await;
    let _a = Client::connect_as(server.address(), "a").await;
    let news = json!({ "a": { "status": "ready" } });
    assert_eq!(client.publication().await.1, news);
    client.result("sub_refresh", refresh(&["b"])).await;
    let push = client.push().await;
    assert_eq!(push["unsubscribe"]["code"], 2500, "{push}");
}

/// Then it need not name anybody, also not when it is renewed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_is_only_needed_where_not_everybody_may_watch() {
    let server = open_server().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    let token = token(&json!({ "sub": "42", "channel": "status" }));
    let mut request = watch(&["robot"]);
    request["token"] = json!(token);
    client.result("subscribe", request).await;
    let renewal = json!({ "channel": "status", "token": token });
    client.result("sub_refresh", renewal).await;
    let _robot = Client::connect_as(server.address(), "robot").await;
    assert_eq!(news(&mut client).await, json!({ "status": "ready" }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_says_whom_a_client_may_watch() {
    let connect = async |Json(question): Json<Value>| {
        let user = &question["data"];
        Json(json!({ "result": { "user": user, "hidden": user == "ghost" } }))
    };
    let subscribe = async |Json(question): Json<Value>| {
        assert_eq!(question["channel"], "status");
        assert_eq!(question["data"], json!({ "ids": ["ghost", "robot", "x"] }));
        Json(match question["user"].as_str() {
            Some("friend") => json!({ "result": { "ids": ["ghost", "robot"] } }),
            // This one forgets to say it.
            _ => json!({ "result": {} }),
        })
    };
    let router = Router::new()
        .route("/connect", post(connect))
        .route("/subscribe", post(subscribe));
    let backend = serve(router).await;
    let endpoints =
        ["connect", "subscribe"].map(|event| format!("[{event}]\nurl = \"{backend}/{event}\"\n"));
    let config = config().set("WATCH_STATUSES", "backend");
    let server = config.set("BACKEND", endpoints.concat()).start().await;
    let connect = |user: &str| Client::connect_with(server.address(), json!({ "data": user }));
    let _ghost = connect("ghost").await;
    // The answer is newer than what was said before.
    let update = json!({ "id": "robot", "hidden": true });
    server.result("status_update", update).await;
    let _robot = connect("robot").await;
    let mut client = connect("friend").await.0;
    let request = watch(&["ghost", "robot", "x"]);
    let result = client.result("subscribe", request.clone()).await;
    let mut data = result["data"].clone();
    assert_eq!(data.as_object().unwrap().len(), 2, "{data}");
    if data["robot"] == offline() {
        // Nobody has been told yet that it came a moment ago.
        data["robot"] = client.publication().await.1["robot"].take();
    }
    let expected = json!({ "ghost": offline(), "robot": { "status": "ready" } });
    assert_eq!(data, expected);
    let mut stranger = connect("stranger").await.0;
    assert_eq!(stranger.error("subscribe", request).await, 103);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_what_makes_no_sense() {
    let server = config().set("WATCH_STATUSES", "users").start().await;
    let mut anonymous = Client::connect(server.address()).await;
    assert_eq!(anonymous.error("subscribe", watch(&["a"])).await, 103);
    // Nobody could ask for it.
    assert_eq!(set(&mut anonymous, "busy").await, Err(103));

    let mut client = Client::connect_as(server.address(), "42").await;
    let nobody = json!({ "channel": "status" });
    assert_eq!(client.error("subscribe", nobody).await, 107);
    for status in ["offline", "Ready", "online", ""] {
        assert_eq!(set(&mut client, status).await, Err(108), "{status}");
    }
    assert_eq!(client.rpc("status:set", json!({})).await, Err(107));
    assert_eq!(client.rpc("status:get", json!({})).await, Err(104));
    client.result("subscribe", watch(&["42"])).await;
    let publication = json!({ "channel": "status", "data": 1 });
    assert_eq!(client.error("publish", publication.clone()).await, 103);
    let answer = server.call("publish", publication).await;
    assert_eq!(answer["error"]["code"], 108);
    // The server could not know whom the client is to watch.
    let order = json!({ "user": "42", "channel": "status" });
    let answer = server.call("subscribe", order).await;
    assert_eq!(answer["error"]["code"], 108);
    // It has watched itself all the time.
    set(&mut client, "charging").await.unwrap();
    while client.publication().await.1["42"]["status"] != "charging" {}
}
