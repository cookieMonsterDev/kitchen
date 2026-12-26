//! What the settings of a namespace do for its channels.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::support::{Client, ServerConfig, token, wait_until};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_can_be_for_certain_users() {
    let namespaces = "[default]
        user_limited_channels = true
        [numbers]
        subscribe = \"users\"
        name_pattern = \"^[0-9]+$\"
        [me]";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let config = config.set("PERSONAL_CHANNEL_NAMESPACE", "me");
    let server = config.start().await;

    let connect = json!({ "token": token(&json!({ "sub": "42" })) });
    let (mut client, result) = Client::connect_with(server.address(), connect).await;
    assert_eq!(result["subs"], json!({ "me:#42": {} }));
    server.publish("me:#42", "personal").await;
    assert_eq!(client.publication().await.1, "personal");

    client.subscribe("dialog#7,42").await;
    client.subscribe("numbers:1").await;
    for (channel, code) in [
        ("dialog#7", 103),
        ("dialog", 103),
        ("numbers:a", 107),
        ("me:#42", 105),
        ("me:#7", 103),
    ] {
        let request = json!({ "channel": channel });
        assert_eq!(client.error("subscribe", request).await, code, "{channel}");
    }

    let (mut anonymous, result) = Client::connect_with(server.address(), json!({})).await;
    assert_eq!(result["subs"], Value::Null);
    for channel in ["dialog#", "numbers:1"] {
        let request = json!({ "channel": channel });
        assert_eq!(anonymous.error("subscribe", request).await, 103);
    }
}

const WITH_PRESENCE: &str = "[default]
    subscribe = \"users\"
    presence = true
    read_presence = \"subscribers\"
    join_leave = \"requested\"
    [quiet]
    subscribe = \"users\"";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_sees_who_else_is_in_a_channel() {
    let config = ServerConfig::new().set("NAMESPACES", WITH_PRESENCE);
    let server = config.start().await;
    let connect = |user: &str| {
        let token = token(&json!({ "sub": user, "info": { "name": user } }));
        Client::connect_with(server.address(), json!({ "token": token }))
    };
    let room = json!({ "channel": "room" });
    let (mut ann, ann_result) = connect("ann").await;
    assert_eq!(ann.error("presence", room.clone()).await, 103);
    let with_joins = json!({ "channel": "room", "join_leave": true });
    ann.result("subscribe", with_joins).await;
    let info = |user: &str, result: &Value| json!({ "user": user, "client": result["client"], "conn_info": { "name": user } });
    let own_join = json!({ "channel": "room", "join": { "info": info("ann", &ann_result) } });
    assert_eq!(ann.push().await, own_join);

    let mut others = Vec::new();
    for _ in 0..2 {
        let (mut bob, bob_result) = connect("bob").await;
        bob.subscribe("room").await;
        let info = info("bob", &bob_result);
        let join = json!({ "channel": "room", "join": { "info": info } });
        assert_eq!(ann.push().await, join);
        others.push((bob, info));
    }
    let presence = ann.result("presence", room.clone()).await;
    let present = presence["presence"].as_object().unwrap();
    assert_eq!(present.len(), 3);
    for (_, info) in &others {
        assert_eq!(present[info["client"].as_str().unwrap()], *info);
    }
    let stats = ann.result("presence_stats", room.clone()).await;
    assert_eq!(stats, json!({ "num_clients": 3, "num_users": 2 }));
    assert_eq!(server.result("presence", room.clone()).await, presence);
    assert_eq!(server.result("presence_stats", room.clone()).await, stats);

    // One unsubscribes, and the other one is gone.
    let (mut bob, unsubscribed) = others.pop().unwrap();
    bob.result("unsubscribe", room.clone()).await;
    let (bob, disconnected) = others.pop().unwrap();
    let leave = |info: Value| json!({ "channel": "room", "leave": { "info": info } });
    assert_eq!(ann.push().await, leave(unsubscribed));
    drop(bob);
    assert_eq!(ann.push().await, leave(disconnected));
    let stats = ann.result("presence_stats", room).await;
    assert_eq!(stats, json!({ "num_clients": 1, "num_users": 1 }));

    // Without the setting nobody is counted.
    let quiet = json!({ "channel": "quiet:1" });
    assert_eq!(ann.error("presence", quiet.clone()).await, 108);
    let answer = server.call("presence_stats", quiet).await;
    assert_eq!(answer["error"]["code"], 108);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_decides_who_learns_that_others_join() {
    let namespaces = "[never]
        subscribe = \"users\"
        [requested]
        subscribe = \"users\"
        presence = true
        join_leave = \"requested\"
        [always]
        subscribe = \"users\"
        presence = true
        join_leave = \"always\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.start().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    for (channel, is_requested, expected) in [
        ("never:1", true, 0),
        ("requested:1", false, 0),
        ("requested:2", true, 1),
        ("always:1", false, 1),
    ] {
        let request = json!({ "channel": channel, "join_leave": is_requested });
        client.result("subscribe", request).await;
        // What another node publishes can be faster than the join.
        for _ in 0..expected {
            assert!(client.push().await["join"].is_object(), "{channel}");
        }
        server.publish(channel, "end").await;
        assert!(client.push().await["pub"].is_object(), "{channel}");
    }

    // A token can say otherwise: whether others learn about this client, and whether it learns
    // about others.
    let mut other = Client::connect_as(server.address(), "7").await;
    other.subscribe("always:2").await;
    assert!(other.push().await["join"].is_object());
    let with_token = |channel: &str, overrides: Value| {
        let claims = json!({ "sub": "42", "channel": channel, "override": overrides });
        json!({ "channel": channel, "token": token(&claims) })
    };
    let silent = json!({ "join_leave": { "value": false } });
    client
        .result("subscribe", with_token("always:2", silent))
        .await;
    let curious = json!({ "force_push_join_leave": { "value": true } });
    client
        .result("subscribe", with_token("requested:3", curious))
        .await;
    assert_eq!(client.push().await["join"]["info"]["user"], "42");
    let mut third = Client::connect_as(server.address(), "third").await;
    for channel in ["always:2", "requested:3"] {
        third.subscribe(channel).await;
        let join = client.push().await;
        assert_eq!(join["channel"], channel);
        assert_eq!(join["join"]["info"]["user"], "third");
    }
    assert_eq!(other.push().await["join"]["info"]["user"], "third");
}

/// Nobody could tell that such a client left when its node is gone, so nobody hears that it came.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn others_only_learn_about_clients_that_are_in_the_presence() {
    let namespaces = "[without]
        subscribe = \"users\"
        [with]
        subscribe = \"users\"
        presence = true
        join_leave = \"always\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.start().await;
    let mut observer = Client::connect_as(server.address(), "observer").await;
    observer.subscribe("with:1").await;
    assert_eq!(
        observer.push().await["join"]["info"]["user"],
        "observer",
        "its own join"
    );
    let request = json!({ "channel": "without:1", "join_leave": true });
    observer.result("subscribe", request).await;

    let on = json!({ "value": true });
    let off = json!({ "value": false });
    for (channel, overrides, is_announced) in [
        ("with:1", json!({ "presence": off }), false),
        (
            "with:1",
            json!({ "presence": off, "join_leave": on }),
            false,
        ),
        ("without:1", json!({ "join_leave": on }), false),
        ("without:1", json!({ "presence": on }), false),
        (
            "without:1",
            json!({ "presence": on, "join_leave": on }),
            true,
        ),
    ] {
        let mut client = Client::connect_as(server.address(), "42").await;
        let claims = json!({ "sub": "42", "channel": channel, "override": overrides });
        let request = json!({ "channel": channel, "token": token(&claims) });
        client.result("subscribe", request).await;
        let unsubscribe = json!({ "channel": channel });
        client.result("unsubscribe", unsubscribe).await;
        if is_announced {
            for kind in ["join", "leave"] {
                let push = observer.push().await;
                assert_eq!(push[kind]["info"]["user"], "42", "{overrides}: {push}");
            }
        }
        server.publish(channel, "end").await;
        let push = observer.push().await;
        assert!(push["pub"].is_object(), "{overrides}: {push}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_can_be_for_users_subscribers_or_everyone() {
    let namespaces = "[a]
        subscribe = \"users\"
        publish = \"subscribers\"
        [b]
        subscribe = \"everyone\"
        publish = \"everyone\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.start().await;
    let mut known = Client::connect_as(server.address(), "42").await;
    let mut anonymous = Client::connect(server.address()).await;
    let publication = |channel: &str| json!({ "channel": channel, "data": 1 });
    assert_eq!(known.error("publish", publication("a:1")).await, 103);
    known.subscribe("a:1").await;
    known.result("publish", publication("a:1")).await;

    for (method, channel, is_allowed) in [
        ("subscribe", "a:1", false),
        ("publish", "a:1", false),
        ("subscribe", "b:1", true),
        ("publish", "b:1", true),
    ] {
        let reply = anonymous.call(method, publication(channel)).await;
        assert_eq!(reply[method].is_object(), is_allowed, "{reply}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_user_has_a_channel_if_its_name_is_possible() {
    let config = ServerConfig::new().set("PERSONAL_CHANNEL_NAMESPACE", "me");
    let config = config
        .set("NAMESPACES", "[me]")
        .set("MAX_CHANNEL_NAME_BYTES", 10);
    let server = config.start().await;
    for (user, expected) in [
        ("42", json!({ "me:#42": {} })),
        ("a-very-long-name", json!(null)),
    ] {
        let connect = json!({ "token": token(&json!({ "sub": user })) });
        let (_, result) = Client::connect_with(server.address(), connect).await;
        assert_eq!(result["subs"], expected, "{user}");
    }
}

/// The names from another node take more than one message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_of_channels_can_be_long() {
    const COUNT: usize = 1500;
    let server = ServerConfig::new()
        .set("MAX_SUBSCRIPTIONS", COUNT)
        .set("MAX_COMMANDS_PER_SECOND", 100_000)
        .start()
        .await;
    let mut client = Client::connect(server.address()).await;
    let names: BTreeSet<_> = (0..COUNT).map(|number| format!("{number:0>200}")).collect();
    for name in &names {
        client.subscribe(name).await;
    }
    for _ in 0..2 {
        let result = server.result("channels", json!({})).await;
        let channels = result["channels"].as_object().unwrap();
        assert!(channels.keys().eq(&names));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_lists_channels_with_subscribers() {
    let server = ServerConfig::new().start().await;
    let mut clients = Vec::new();
    for number in 0..6 {
        let mut client = Client::connect(server.address()).await;
        client.subscribe("all").await;
        client.subscribe(&format!("half:{}", number % 2)).await;
        clients.push(client);
    }
    let result = server.result("channels", json!({})).await;
    let expected = json!({
        "all": { "num_clients": 6 },
        "half:0": { "num_clients": 3 },
        "half:1": { "num_clients": 3 },
    });
    assert_eq!(result["channels"], expected);
    let result = server
        .result("channels", json!({ "pattern": "half:*" }))
        .await;
    let names: BTreeSet<_> = result["channels"].as_object().unwrap().keys().collect();
    assert_eq!(names.len(), 2);

    let numbers = async || {
        let info = server.result("info", json!({})).await;
        let nodes = info["nodes"].as_array().unwrap();
        ["num_clients", "num_subs", "num_channels"].map(|name| {
            let numbers = nodes.iter().map(|node| node[name].as_u64().unwrap());
            numbers.sum::<u64>()
        })
    };
    // Each node knows the numbers of the others with a delay. The last one is higher when a channel
    // has subscribers on several nodes.
    wait_until("counted", async || {
        let [clients, subscriptions, channels] = numbers().await;
        (clients, subscriptions) == (6, 12) && (3..=9).contains(&channels)
    })
    .await;
}
