//! What the server API does to connections.

use std::{collections::BTreeSet, sync::Arc};

use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::support::{
    Client, Server, ServerConfig, StreamClient, seconds_from_now, serve, start_what_ends_soon,
    token, wait_until,
};

const NAMESPACES: &str = "[default]
    history_size = 10
    history_ttl = \"60s\"
    presence = true
    [optional]
    history_size = 10
    history_ttl = \"60s\"
    recovery = false
    [plain]
    subscribe = \"users\"";

async fn start() -> Server {
    let config = ServerConfig::new().set("NAMESPACES", NAMESPACES);
    config.start().await
}

/// Connections of one user, which are probably on different shards.
async fn devices(server: &Server) -> Vec<(Client, Value)> {
    let mut devices = Vec::new();
    for _ in 0..4 {
        let connect = json!({ "token": token(&json!({ "sub": "42" })) });
        let (client, mut result) = Client::connect_with(server.address(), connect).await;
        devices.push((client, result["client"].take()));
    }
    devices
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_subscribes_and_unsubscribes_a_user() {
    let server = start().await;
    let mut other = Client::connect_as(server.address(), "7").await;
    let mut devices = devices(&server).await;
    server.publish("news", 1).await;
    server.publish("news", 2).await;
    let history = server.result("history", json!({ "channel": "news" })).await;
    let epoch = &history["epoch"];

    let request = json!({
        "user": "42", "channel": "news", "info": { "a": 1 }, "data": "welcome",
        "recover_since": { "offset": 1, "epoch": epoch },
    });
    server.result("subscribe", request).await;
    for (client, id) in &mut devices {
        let push = client.push().await;
        assert_eq!(push["channel"], "news");
        let subscribe = json!({
            "recoverable": true, "positioned": true, "epoch": epoch, "offset": 1, "data": "welcome",
        });
        assert_eq!(push["subscribe"], subscribe);
        assert_eq!(
            client.push().await["pub"],
            json!({ "data": 2, "offset": 2 })
        );
        // Its commands wait until everything above is done.
        client.subscribe("plain:1").await;
        let presence = server
            .result("presence", json!({ "channel": "news" }))
            .await;
        let info = json!({ "user": "42", "client": *id, "chan_info": { "a": 1 } });
        assert_eq!(presence["presence"][id.as_str().unwrap()], info);
    }

    // What comes after the order reaches nobody, also when the node has much to do.
    let publish = |data: &str| json!({ "publish": { "channel": "news", "data": data } });
    let mut commands = vec![publish("open"); 200];
    commands.push(json!({ "unsubscribe": { "user": "42", "channel": "news" } }));
    commands.push(publish("secret"));
    server.call("batch", json!({ "commands": commands })).await;
    for (client, _) in &mut devices {
        for _ in 0..200 {
            assert_eq!(client.push().await["pub"]["data"], "open");
        }
        let push = client.push().await;
        let reason = json!({ "code": 2000, "reason": "server unsubscribe" });
        assert_eq!(push, json!({ "channel": "news", "unsubscribe": reason }));
    }
    let has_no_clients = async || {
        let news = json!({ "channel": "news" });
        let stats = server.result("presence_stats", news).await;
        stats == json!({ "num_clients": 0, "num_users": 0 })
    };
    wait_until("nobody is there", has_no_clients).await;

    server.publish("news", 4).await;
    server.publish("plain:1", 5).await;
    for (client, _) in &mut devices {
        assert_eq!(client.publication().await.0, "plain:1");
    }
    other.subscribe("plain:1").await;
}

/// A backend that tells when it is asked, and then waits until it may give this answer.
async fn slow_backend(result: Value) -> (String, Arc<Notify>, Arc<Notify>) {
    let (question, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (is_asked, may_answer) = (Arc::clone(&question), Arc::clone(&answer));
    let wait = async move || {
        is_asked.notify_one();
        may_answer.notified().await;
        Json(json!({ "result": result }))
    };
    let url = serve(Router::new().route("/", post(wait))).await;
    (url, question, answer)
}

/// The order waits while the backend answers something else, but what the client followed is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feeds_are_silent_as_well_after_the_order_to_unsubscribe() {
    let (url, question, answer) = slow_backend(json!({})).await;
    let namespaces = "[default]
        subscribe = \"everyone\"
        [default.activity.aim]
        lifetime = \"1m\"";
    let config = ServerConfig::new()
        .set("NAMESPACES", namespaces)
        .set("STATUSES", "ready,busy")
        .set("WATCH_STATUSES", "everyone")
        .set(
            "BACKEND",
            format!("[rpc]\nurl = \"{url}\"\ntimeout = \"30s\""),
        );
    let server = config.start().await;
    let mut robot = Client::connect_as(server.address(), "robot").await;
    robot.subscribe("news").await;
    let mut client = Client::connect_as(server.address(), "42").await;
    let mut witness = Client::connect(server.address()).await;
    let channels = ["news", "activity:news", "status"];
    for client in [&mut client, &mut witness] {
        for channel in channels {
            let request = json!({ "channel": channel, "data": { "ids": ["robot"] } });
            let state = client.result("subscribe", request).await;
            if state["data"]["robot"]["status"] == "offline" {
                // The other node has not heard yet that the robot is there.
                assert_eq!(client.publication().await.0, "status");
            }
        }
    }

    let call = json!({ "id": 100, "rpc": { "method": "wait" } });
    client.send(call).await;
    question.notified().await;
    for channel in ["news", "status"] {
        let request = json!({ "user": "42", "channel": channel });
        server.result("unsubscribe", request).await;
    }
    let aim = json!({ "channel": "news", "kind": "aim" });
    robot.rpc("activity:set", aim).await.unwrap();
    let busy = json!({ "status": "busy" });
    robot.rpc("status:set", busy).await.unwrap();
    server.publish("news", 1).await;
    let mut seen = BTreeSet::new();
    while seen.len() < channels.len() {
        seen.insert(witness.publication().await.0);
    }

    answer.notify_one();
    let reply = client.next().await;
    assert_eq!(reply["id"], 100, "{reply}");
    for channel in channels {
        let push = client.push().await;
        let code = &push["unsubscribe"]["code"];
        assert_eq!((&push["channel"], code), (&json!(channel), &json!(2000)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_can_be_for_one_connection() {
    let server = start().await;
    let mut devices = devices(&server).await;
    let (_, id) = &devices[1];
    let request = json!({ "user": "42", "client": id, "channel": "news" });
    server.result("subscribe", request).await;
    let first_push = devices[1].0.push().await;
    assert!(first_push["subscribe"].is_object(), "{first_push}");
    // The other ones have nothing to do, so theirs would have come first.
    for (client, _) in &mut devices {
        client.subscribe("plain:1").await;
    }
    server.publish("plain:1", 1).await;
    for (client, _) in &mut devices {
        assert_eq!(client.publication().await.0, "plain:1");
    }
    let stats = server
        .result("presence_stats", json!({ "channel": "news" }))
        .await;
    assert_eq!(stats, json!({ "num_clients": 1, "num_users": 1 }));

    let (_, stays) = &devices[2];
    let request = json!({
        "user": "42", "whitelist": [stays], "disconnect": { "code": 4321, "reason": "bye" },
    });
    server.result("disconnect", request).await;
    for (index, (client, _)) in devices.iter_mut().enumerate() {
        if index == 2 {
            client.subscribe("plain:2").await;
        } else {
            assert_eq!(client.closed().await, (4321, "bye".to_owned()));
        }
    }
    server.result("disconnect", json!({ "user": "42" })).await;
    let reason = devices[2].0.closed().await;
    assert_eq!(reason, (3503, "force disconnect".to_owned()));
}

/// It decides for itself, whatever clients may ask for in the namespace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_can_let_a_client_go_on_after_a_position() {
    let server = start().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    let first = json!({ "channel": "optional:1", "data": 1 });
    let position = server.result("publish", first).await;
    server.publish("optional:1", 2).await;
    for (channel, is_recoverable) in [("optional:1", true), ("plain:1", false)] {
        let request = json!({
            "user": "42", "channel": channel,
            "recover_since": { "offset": 1, "epoch": position["epoch"] },
        });
        server.result("subscribe", request).await;
        let push = client.push().await;
        let expected = if is_recoverable {
            json!(true)
        } else {
            json!(null)
        };
        assert_eq!(push["subscribe"]["recoverable"], expected, "{push}");
    }
}

/// Over HTTP, nothing is written while the messages are queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_is_not_too_slow_for_the_messages_that_it_missed() {
    const COUNT: usize = 2000;
    let namespaces = format!(
        "[default]\nhistory_size = {COUNT}\nhistory_ttl = \"60s\"\n\
         max_recovered = {COUNT}\npresence = true\njoin_leave = \"always\"",
    );
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.set("MAX_WAITING_BYTES", 100_000).start().await;
    // Its name is in every message, so all of them together are too large, but not the last ones.
    let channel = "a".repeat(200);
    let publish = json!({ "publish": { "channel": channel, "data": 1 } });
    let result = server
        .result("history", json!({ "channel": channel }))
        .await;
    let batch = json!({ "commands": vec![publish; COUNT] });
    let answer = server.call("batch", batch).await;
    assert_eq!(answer["replies"].as_array().unwrap().len(), COUNT);
    let subscribe = async |user, offset| {
        let connect = json!({ "token": token(&json!({ "sub": user })) });
        let mut client = StreamClient::open(server.address(), false, connect).await;
        assert!(client.next().await["connect"].is_object());
        let since = json!({ "offset": offset, "epoch": result["epoch"] });
        let request = json!({ "user": user, "channel": channel, "recover_since": since });
        server.result("subscribe", request).await;
        assert!(client.next().await["push"]["subscribe"].is_object());
        client
    };

    let mut client = subscribe("42", 0).await;
    let end = client.next().await;
    assert_eq!(end["push"]["unsubscribe"]["code"], 2500, "{end}");
    let again = client.next().await;
    assert_eq!(again["push"]["subscribe"]["offset"], COUNT, "{again}");
    assert!(client.next().await["push"]["join"].is_object());

    let first = COUNT - 250;
    let mut client = subscribe("43", first).await;
    for offset in first + 1..=COUNT {
        assert_eq!(client.next().await["push"]["pub"]["offset"], offset);
    }
    assert!(client.next().await["push"]["join"].is_object());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_learns_that_it_cannot_go_on_after_a_position_and_stays_subscribed() {
    let server = start().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    server.publish("news", 1).await;
    let request = json!({
        "user": "42", "channel": "news", "recover_since": { "offset": 0, "epoch": "other" },
    });
    server.result("subscribe", request).await;
    assert_eq!(client.push().await["subscribe"]["offset"], 1);
    let reason = json!({ "code": 2500, "reason": "insufficient state" });
    assert_eq!(client.push().await["unsubscribe"], reason);
    assert_eq!(client.push().await["subscribe"]["offset"], 1);
    server.publish("news", 2).await;
    assert_eq!(client.publication().await, ("news".to_owned(), json!(2)));
    let channel = json!({ "channel": "news" });
    let stats = server.result("presence_stats", channel).await;
    assert_eq!(stats["num_clients"], 1);
}

/// The backend lets a client in, and takes that back before its answer is here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orders_count_while_the_client_connects() {
    let admission = json!({ "user": "42", "channels": ["news", "old"] });
    let (url, question, answer) = slow_backend(admission).await;
    let config = ServerConfig::new().set(
        "BACKEND",
        format!("[connect]\nurl = \"{url}\"\ntimeout = \"30s\""),
    );
    let server = config.start().await;
    let mut client = Client::open(server.address()).await;
    client.send(json!({ "id": 1, "connect": {} })).await;
    question.notified().await;
    for (user, channel) in [("42", "old"), ("43", "news")] {
        let request = json!({ "user": user, "channel": channel });
        server.result("unsubscribe", request).await;
    }
    server.result("disconnect", json!({ "user": "43" })).await;
    answer.notify_one();
    assert!(client.next().await["connect"].is_object());
    let push = client.push().await;
    assert_eq!(push["channel"], "old");
    assert_eq!(push["unsubscribe"]["code"], 2000);
    for channel in ["old", "news"] {
        server.publish(channel, 1).await;
    }
    assert_eq!(client.publication().await.0, "news");

    let mut client = Client::open(server.address()).await;
    client.send(json!({ "id": 1, "connect": {} })).await;
    question.notified().await;
    server.result("disconnect", json!({ "user": "42" })).await;
    answer.notify_one();
    let end = client.next_or_closed().await.unwrap_err();
    assert_eq!(end.0, 3503);
}

/// Otherwise the client would get with the answer what was published after the order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_to_unsubscribe_counts_while_the_client_subscribes() {
    let (url, question, answer) = slow_backend(json!({})).await;
    let namespaces = "[default]
        subscribe = \"backend\"
        history_size = 10
        history_ttl = \"1m\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces).set(
        "BACKEND",
        format!("[subscribe]\nurl = \"{url}\"\ntimeout = \"30s\""),
    );
    let server = config.start().await;
    let publication = json!({ "channel": "news", "data": 1 });
    let start = server.result("publish", publication).await;
    let mut client = Client::connect_as(server.address(), "42").await;

    let recover =
        json!({ "channel": "news", "recover": true, "offset": 1, "epoch": start["epoch"] });
    client
        .send(json!({ "id": 100, "subscribe": recover }))
        .await;
    question.notified().await;
    let request = json!({ "user": "42", "channel": "news" });
    server.result("unsubscribe", request).await;
    server.publish("news", 2).await;
    answer.notify_one();
    let reply = client.next().await;
    assert_eq!(reply, json!({ "id": 100, "subscribe": {} }));
    assert_eq!(client.push().await["unsubscribe"]["code"], 2000);

    answer.notify_one();
    client.subscribe("news").await;
    server.publish("news", 3).await;
    assert_eq!(client.publication().await.1, 3);
}

/// Clients would subscribe again after another reason, or connect again where the server has
/// subscribed them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_to_unsubscribe_counts_while_the_subscription_ends() {
    let expired = json!({ "expired": true });
    let (url, question, answer) = slow_backend(expired).await;
    let namespaces = "[default]
        backend_renews_subscriptions = true";
    let config = ServerConfig::new().set("NAMESPACES", namespaces).set(
        "BACKEND",
        format!("[sub_refresh]\nurl = \"{url}\"\ntimeout = \"30s\""),
    );
    let server = config.start().await;
    for is_server_side in [false, true] {
        let mut client = start_what_ends_soon(async |expire_at| {
            let mut claims = json!({ "sub": "42" });
            if is_server_side {
                claims["subs"] = json!({ "news": { "expire_at": expire_at } });
            }
            let mut client = Client::open(server.address()).await;
            let connect = json!({ "token": token(&claims) });
            client.try_result("connect", connect).await?;
            if !is_server_side {
                let claims = json!({ "sub": "42", "channel": "news", "expire_at": expire_at });
                let request = json!({ "channel": "news", "token": token(&claims) });
                client.try_result("subscribe", request).await?;
            }
            Ok(client)
        })
        .await;
        question.notified().await;
        let request = json!({ "user": "42", "channel": "news" });
        server.result("unsubscribe", request).await;
        answer.notify_one();
        assert_eq!(client.push().await["unsubscribe"]["code"], 2000);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_changes_how_long_a_user_stays() {
    let server = start().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    let request = json!({ "user": "42", "channel": "news" });
    server.result("subscribe", request).await;
    assert!(client.push().await["subscribe"].is_object());
    let request = json!({
        "user": "42", "expire_at": seconds_from_now(100), "info": { "name": "Ann" },
    });
    server.result("refresh", request).await;
    let push = client.push().await;
    assert_eq!(push["refresh"]["expires"], true);
    let presence = server
        .result("presence", json!({ "channel": "news" }))
        .await;
    let infos: Vec<_> = presence["presence"].as_object().unwrap().values().collect();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0]["conn_info"], json!({ "name": "Ann" }));
    assert!((98..=100).contains(&push["refresh"]["ttl"].as_u64().unwrap()));
    server
        .result("refresh", json!({ "user": "42", "expired": true }))
        .await;
    assert_eq!(
        client.closed().await,
        (3005, "connection expired".to_owned())
    );
}

/// A client keeps the position in a channel that the server chose, and sends it with `connect`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_recovers_the_channels_that_the_server_chose() {
    let server = start().await;
    let token = token(&json!({ "sub": "42", "channels": ["news"] }));
    let connect = json!({ "token": token });
    let (client, result) = Client::connect_with(server.address(), connect).await;
    let epoch = &result["subs"]["news"]["epoch"];
    drop(client);
    server.publish("news", 1).await;
    let news = json!({ "recover": true, "offset": 0, "epoch": epoch });
    let connect = json!({ "token": token, "subs": { "news": news, "plain:1": {} } });
    let (mut client, result) = Client::connect_with(server.address(), connect).await;
    let subs = result["subs"].as_object().unwrap();
    assert_eq!(subs.len(), 1, "{result}");
    assert_eq!(subs["news"]["recovered"], true, "{result}");
    assert_eq!(
        subs["news"]["publications"],
        json!([{ "data": 1, "offset": 1 }])
    );
    server.publish("news", 2).await;
    assert_eq!(client.publication().await.1, 2);
}
