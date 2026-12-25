//! What the server API does to connections.

use serde_json::{Value, json};

use crate::support::{Client, Server, ServerConfig, StreamClient, seconds_from_now, token};

const NAMESPACES: &str = "[default]
    history_size = 10
    history_ttl = \"60s\"
    force_recovery = true
    presence = true
    [optional]
    history_size = 10
    history_ttl = \"60s\"
    [plain]
    allow_subscribe_for_client = true";

async fn start() -> Server {
    let config = ServerConfig::new().set("NAMESPACES", NAMESPACES);
    config.start().await
}

/// Connections of one user, which are probably on different shards.
async fn devices(server: &Server) -> Vec<(Client, Value)> {
    let mut devices = Vec::new();
    for _ in 0..4 {
        let connect = json!({ "token": token(&json!({ "sub": "42" })) });
        let (client, mut result) = Client::connect_with(&server.address, connect).await;
        devices.push((client, result["client"].take()));
    }
    devices
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_subscribes_and_unsubscribes_a_user() {
    let server = start().await;
    let mut other = Client::connect_as(&server.address, "7").await;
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
    server.publish("news", 3).await;

    let request = json!({ "user": "42", "channel": "news" });
    server.result("unsubscribe", request).await;
    for (client, _) in &mut devices {
        assert_eq!(client.push().await["pub"]["data"], 3);
        let push = client.push().await;
        let reason = json!({ "code": 2000, "reason": "server unsubscribe" });
        assert_eq!(push, json!({ "channel": "news", "unsubscribe": reason }));
    }
    let stats = server
        .result("presence_stats", json!({ "channel": "news" }))
        .await;
    assert_eq!(stats, json!({ "num_clients": 0, "num_users": 0 }));

    server.publish("news", 4).await;
    server.publish("plain:1", 5).await;
    for (client, _) in &mut devices {
        assert_eq!(client.publication().await.0, "plain:1");
    }
    other.subscribe("plain:1").await;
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
    let mut client = Client::connect_as(&server.address, "42").await;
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
         recovery_max_publication_limit = {COUNT}\n\
         join_leave = true\nforce_push_join_leave = true",
    );
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.set("MAX_WAITING_BYTES", 100_000).start().await;
    let connect = json!({ "token": token(&json!({ "sub": "42" })) });
    let mut client = StreamClient::open(&server.address, false, connect).await;
    assert!(client.next().await["connect"].is_object());
    // Its name is in every message, so all of them together are too large, but not the last ones.
    let channel = "a".repeat(200);
    let publish = json!({ "publish": { "channel": channel, "data": 1 } });
    let result = server
        .result("history", json!({ "channel": channel }))
        .await;
    let batch = json!({ "commands": vec![publish; COUNT] });
    let answer = server.call("batch", batch).await;
    assert_eq!(answer["replies"].as_array().unwrap().len(), COUNT);
    let mut subscribe = async |offset| {
        let since = json!({ "offset": offset, "epoch": result["epoch"] });
        let request = json!({ "user": "42", "channel": channel, "recover_since": since });
        server.result("subscribe", request).await;
        assert!(client.next().await["push"]["subscribe"].is_object());
        client.next().await["push"].take()
    };
    assert_eq!(subscribe(0).await["unsubscribe"]["code"], 2500);
    let first = COUNT - 250;
    assert_eq!(subscribe(first).await["pub"]["offset"], first + 1);
    for offset in first + 2..=COUNT {
        assert_eq!(client.next().await["push"]["pub"]["offset"], offset);
    }
    assert!(client.next().await["push"]["join"].is_object());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_learns_that_it_cannot_go_on_after_a_position() {
    let server = start().await;
    let mut client = Client::connect_as(&server.address, "42").await;
    server.publish("news", 1).await;
    let request = json!({
        "user": "42", "channel": "news", "recover_since": { "offset": 0, "epoch": "other" },
    });
    server.result("subscribe", request).await;
    assert_eq!(client.push().await["subscribe"]["offset"], 1);
    let reason = json!({ "code": 2500, "reason": "insufficient state" });
    assert_eq!(client.push().await["unsubscribe"], reason);
    let channel = json!({ "channel": "news" });
    let stats = server.result("presence_stats", channel).await;
    assert_eq!(stats["num_clients"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_changes_how_long_a_user_stays() {
    let server = start().await;
    let mut client = Client::connect_as(&server.address, "42").await;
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
    let (client, result) = Client::connect_with(&server.address, connect).await;
    let epoch = &result["subs"]["news"]["epoch"];
    drop(client);
    server.publish("news", 1).await;
    let news = json!({ "recover": true, "offset": 0, "epoch": epoch });
    let connect = json!({ "token": token, "subs": { "news": news, "plain:1": {} } });
    let (mut client, result) = Client::connect_with(&server.address, connect).await;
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
