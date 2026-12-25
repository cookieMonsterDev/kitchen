//! What clients do in channels, and who learns about it.

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{Client, Server, ServerConfig, token};

const NAMESPACES: &str = "[default]
    subscribe = \"everyone\"
    history_size = 10
    history_ttl = \"60s\"
    [default.activity.aim]
    lifetime = \"60s\"
    max_data_bytes = 9
    max_listed = 2
    [default.activity.flash]
    lifetime = \"1s\"
    [default.activity.repair]
    set = \"users\"
    lifetime = \"60s\"
    min_interval = \"30s\"
    [default.activity.record]
    set = \"nobody\"
    lifetime = \"60s\"
    [quiet]
    subscribe = \"everyone\"";

const SET: &str = "activity:set";
const CLEAR: &str = "activity:clear";

async fn start() -> Server {
    let config = ServerConfig::new().set("NAMESPACES", NAMESPACES);
    config.start().await
}

/// A client without a user in the channel `room`, and its ID.
async fn visitor(server: &Server) -> (Client, String) {
    let (mut client, result) = Client::connect_with(server.address(), json!({})).await;
    client.subscribe("room").await;
    let id = result["client"].as_str().unwrap().to_owned();
    (client, id)
}

/// A client that follows what goes on in the channel `room`, and what it has learned first.
async fn follower(server: &Server) -> (Client, Value) {
    let (mut client, _) = visitor(server).await;
    let feed = json!({ "channel": "activity:room" });
    let mut result = client.result("subscribe", feed).await;
    (client, result["data"].take())
}

/// What the follower learns next.
async fn change(follower: &mut Client) -> Value {
    let (channel, data) = follower.publication().await;
    assert_eq!(channel, "activity:room");
    data
}

fn of(kind: &str) -> Value {
    json!({ "channel": "room", "kind": kind })
}

fn aim(data: impl Into<Value>) -> Value {
    json!({ "channel": "room", "kind": "aim", "data": data.into() })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn followers_learn_what_others_do_and_nothing_twice() {
    let server = start().await;
    let (mut early, state) = follower(&server).await;
    assert_eq!(state, json!({}));
    let mut devices = Vec::new();
    for _ in 0..2 {
        let token = token(&json!({ "sub": "ann", "info": { "name": "Ann" } }));
        let connect = json!({ "token": token });
        let (mut client, _) = Client::connect_with(server.address(), connect).await;
        client.subscribe("room").await;
        devices.push(client);
    }
    let times = devices[0].rpc(SET, aim(1)).await;
    let expected = json!({ "lifetime_ms": 60_000, "min_interval_ms": 100 });
    assert_eq!(times, Ok(expected));
    let ann = json!({ "id": "ann", "conn_info": { "name": "Ann" }, "data": 1 });
    let expected = json!({ "aim": { "count": 1, "active": [ann], "ended": [] } });
    assert_eq!(change(&mut early).await, expected);

    // The other device does the same, and one of them stops. That is no news, unlike somebody else.
    devices[1].rpc(SET, aim(1)).await.unwrap();
    sleep(Duration::from_millis(300)).await;
    devices[0].rpc(CLEAR, of("aim")).await.unwrap();
    sleep(Duration::from_millis(300)).await;
    let (mut client, id) = visitor(&server).await;
    client.rpc(SET, of("aim")).await.unwrap();
    let anonymous = json!({ "id": id, "anonymous": true });
    let expected = json!({ "aim": { "count": 2, "active": [anonymous], "ended": [] } });
    assert_eq!(change(&mut early).await, expected);

    // Whoever comes later knows the same.
    let (mut late, state) = follower(&server).await;
    let expected = json!({ "aim": { "count": 2, "active": [ann, anonymous], "ended": [] } });
    assert_eq!(state, expected);
    devices[1].rpc(SET, aim(2)).await.unwrap();
    client.rpc(CLEAR, of("aim")).await.unwrap();
    for follower in [&mut early, &mut late] {
        let mut ann = ann.clone();
        ann["data"] = json!(2);
        let expected = json!({ "aim": { "count": 1, "active": [ann], "ended": [id] } });
        assert_eq!(change(follower).await, expected);
    }

    // Nothing of this is a message of the channel.
    let history = json!({ "channel": "room", "limit": -1 });
    let history = server.result("history", history).await;
    assert_eq!(history["publications"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_activity_ends_without_a_word_of_its_client() {
    let server = start().await;
    let (mut follower, _) = follower(&server).await;
    for way in ["unsubscribe", "close", "unsubscribed", "disconnected"] {
        let mut client = Client::connect_as(server.address(), way).await;
        client.subscribe("room").await;
        client.rpc(SET, of("aim")).await.unwrap();
        client.rpc(SET, of("repair")).await.unwrap();
        let began = change(&mut follower).await;
        assert_eq!(began["aim"]["active"], json!([{ "id": way }]));
        let of_user = json!({ "user": way, "channel": "room" });
        match way {
            "unsubscribe" => {
                let room = json!({ "channel": "room" });
                client.result("unsubscribe", room).await;
            }
            "close" => drop(client),
            "unsubscribed" => {
                server.result("unsubscribe", of_user).await;
            }
            _ => {
                server.result("disconnect", of_user).await;
            }
        }
        let ended = json!({ "count": 0, "active": [], "ended": [way] });
        // From another node they can come one after the other.
        let mut left = BTreeSet::from(["aim", "repair"].map(str::to_owned));
        while !left.is_empty() {
            for (kind, change) in change(&mut follower).await.as_object().unwrap() {
                assert_eq!(*change, ended);
                assert!(left.remove(kind), "{kind}");
            }
        }
    }

    // This one falls silent after it has renewed what it does.
    let (mut client, id) = visitor(&server).await;
    let mut renewed = Instant::now();
    for _ in 0..3 {
        renewed = Instant::now();
        client.rpc(SET, of("flash")).await.unwrap();
        sleep(Duration::from_millis(600)).await;
    }
    assert_eq!(change(&mut follower).await["flash"]["count"], 1);
    assert_eq!(change(&mut follower).await["flash"]["ended"], json!([id]));
    assert!(renewed.elapsed() >= Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_channel_learns_a_number_and_some_names() {
    let server = start().await;
    let (mut follower, _) = follower(&server).await;
    let mut visitors = Vec::new();
    for count in 1..=4 {
        let (mut client, id) = visitor(&server).await;
        client.rpc(SET, of("aim")).await.unwrap();
        visitors.push((client, id));
        let change = change(&mut follower).await;
        assert_eq!(change["aim"]["count"], count);
        let is_listed = change["aim"]["active"] != json!([]);
        assert_eq!(is_listed, count <= 2, "{change}");
    }
    let (mut first, id) = visitors.remove(0);
    first.rpc(CLEAR, of("aim")).await.unwrap();
    let next = json!({ "id": visitors[1].1, "anonymous": true });
    let expected = json!({ "aim": { "count": 3, "active": [next], "ended": [id] } });
    assert_eq!(change(&mut follower).await, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_settings_and_the_token_decide_who_does_what() {
    let server = start().await;
    let (mut client, _) = visitor(&server).await;
    let long = "a".repeat(8);
    for (method, request, code) in [
        ("activity:watch", of("aim"), 104),
        (SET, json!({ "channel": "room" }), 107),
        (SET, json!([]), 107),
        (CLEAR, json!({ "kind": "aim" }), 107),
        (SET, of("dance"), 108),
        (CLEAR, of("dance"), 108),
        (SET, json!({ "channel": "quiet:1", "kind": "aim" }), 108),
        (SET, json!({ "channel": "no:1", "kind": "aim" }), 102),
        (SET, json!({ "channel": "other", "kind": "aim" }), 103),
        (SET, of("repair"), 103),
        (SET, of("record"), 103),
        (SET, aim(long.as_str()), 106),
    ] {
        let result = client.rpc(method, request.clone()).await;
        assert_eq!(result, Err(code), "{method} {request}");
    }
    client.rpc(SET, aim(&long[1..])).await.unwrap();

    // Stopping is always possible, but does not make the next start come sooner.
    let mut user = Client::connect_as(server.address(), "42").await;
    user.subscribe("room").await;
    for expected in [Ok(()), Ok(()), Err(111), Err(111)] {
        let result = user.rpc(SET, of("repair")).await;
        assert_eq!(result.map(|_| ()), expected);
        user.rpc(CLEAR, of("repair")).await.unwrap();
    }

    for (is_allowed, kind, expected) in [(true, "record", Ok(())), (false, "aim", Err(103))] {
        let mut client = Client::connect_as(server.address(), "42").await;
        let claims = json!({
            "sub": "42", "channel": "room", "override": { "activity": { "value": is_allowed } },
        });
        let subscribe = json!({ "channel": "room", "token": token(&claims) });
        client.result("subscribe", subscribe).await;
        assert_eq!(client.rpc(SET, of(kind)).await.map(|_| ()), expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_leaves_a_channel_no_longer_follows_it() {
    let server = start().await;
    let feed = json!({ "channel": "activity:room" });
    let room = json!({ "channel": "room" });
    let mut client = Client::connect_as(server.address(), "42").await;
    // SDKs try again, because the subscription to the channel may be on its way.
    let error = &client.call("subscribe", feed.clone()).await["error"];
    let expected = json!({ "code": 103, "message": "permission denied", "temporary": true });
    assert_eq!(*error, expected);
    let of_quiet = json!({ "channel": "activity:quiet:1" });
    assert_eq!(client.error("subscribe", of_quiet).await, 108);

    let ended = |channel: &str| {
        let reason = json!({ "code": 2000, "reason": "server unsubscribe" });
        json!({ "channel": channel, "unsubscribe": reason })
    };
    for is_forced in [false, true] {
        client.subscribe("room").await;
        client.subscribe("activity:room").await;
        if is_forced {
            let request = json!({ "user": "42", "channel": "room" });
            server.result("unsubscribe", request).await;
            assert_eq!(client.push().await, ended("room"));
        } else {
            client.result("unsubscribe", room.clone()).await;
        }
        assert_eq!(client.push().await, ended("activity:room"));
    }

    // A token can let a client see what goes on without the messages, and so can the server.
    let claims = json!({ "sub": "42", "channel": "activity:room" });
    let with_token = json!({ "channel": "activity:room", "token": token(&claims) });
    client.result("subscribe", with_token).await;
    let connect = json!({ "token": token(&json!({ "sub": "7", "channels": ["activity:room"] })) });
    let (mut other, result) = Client::connect_with(server.address(), connect).await;
    assert_eq!(result["subs"]["activity:room"]["data"], json!({}));
    client.subscribe("room").await;
    client.rpc(SET, of("aim")).await.unwrap();
    for follower in [&mut client, &mut other] {
        assert_eq!(change(follower).await["aim"]["count"], 1);
    }
    client.result("unsubscribe", room.clone()).await;
    for follower in [&mut client, &mut other] {
        assert_eq!(change(follower).await["aim"]["count"], 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_token_changes_what_a_client_may_do() {
    let server = start().await;
    let (mut follower, _) = follower(&server).await;
    let mut client = Client::connect_as(server.address(), "42").await;
    let with_token = |overrides: Value| {
        let claims = json!({ "sub": "42", "channel": "room", "override": overrides });
        json!({ "channel": "room", "token": token(&claims) })
    };
    let allowed = |value: bool| json!({ "activity": { "value": value } });
    client.result("subscribe", with_token(allowed(true))).await;
    for (overrides, aim, record) in [
        (allowed(false), Err(103), Err(103)),
        (json!({}), Ok(()), Err(103)),
        (allowed(true), Ok(()), Ok(())),
    ] {
        client.result("sub_refresh", with_token(overrides)).await;
        sleep(Duration::from_millis(100)).await;
        assert_eq!(client.rpc(SET, of("aim")).await.map(drop), aim);
        assert_eq!(client.rpc(SET, of("record")).await.map(drop), record);
    }
    let both = json!({ "aim": 1, "record": 1 });
    let mut counts = json!({});
    while counts != both {
        for (kind, state) in change(&mut follower).await.as_object().unwrap() {
            counts[kind] = state["count"].clone();
        }
    }
    // What it no longer may do ends at once.
    client.result("sub_refresh", with_token(json!({}))).await;
    let change = change(&mut follower).await;
    assert_eq!(change["record"]["count"], 0);
    assert_eq!(change.get("aim"), None, "{change}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_server_itself_writes_to_a_feed() {
    let server = start().await;
    let (mut client, _) = follower(&server).await;
    let publication = json!({ "channel": "activity:room", "data": 1 });
    assert_eq!(client.error("publish", publication.clone()).await, 103);
    for (method, request) in [
        ("publish", publication),
        ("history", json!({ "channel": "activity:room" })),
        ("presence", json!({ "channel": "activity:room" })),
    ] {
        let answer = server.call(method, request).await;
        assert_eq!(answer["error"]["code"], 108, "{method}: {answer}");
    }
}

/// Apps may have used these names for something else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_names_are_free_while_nothing_uses_them() {
    let namespaces = "[default]\nsubscribe = \"everyone\"\n[activity]\nsubscribe = \"everyone\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.start().await;
    let mut client = Client::connect(server.address()).await;
    for channel in ["activity:1", "status"] {
        client.subscribe(channel).await;
        server.publish(channel, 1).await;
        assert_eq!(client.publication().await, (channel.to_owned(), json!(1)));
    }
    // These are methods of the backend, which this server does not have.
    for method in [SET, "status:set"] {
        assert_eq!(client.rpc(method, json!({})).await, Err(108));
    }
    let answer = server.call("status", json!({ "ids": ["42"] })).await;
    assert_eq!(answer["error"]["code"], 108);
}
