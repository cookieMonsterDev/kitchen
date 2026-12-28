//! Clients that connect and subscribe with tokens.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{Client, Server, ServerConfig, seconds_from_now, start_what_ends_soon, token};

/// Only tokens open anything there.
async fn closed_server() -> Server {
    let namespaces = "[default]\npublish = \"subscribers\"\n[chat]";
    let config = ServerConfig::new().set("ALLOW_ANONYMOUS", false);
    config.set("NAMESPACES", namespaces).start().await
}

/// How the server answers a `connect` with this token: with an error, or with its last words.
async fn refusal(server: &Server, token: &str) -> u64 {
    let mut client = Client::open(server.address()).await;
    let connect = json!({ "id": 1, "connect": { "token": token } });
    client.send(connect).await;
    match client.next_or_closed().await {
        Ok(reply) => {
            let code = reply["error"]["code"].as_u64();
            code.unwrap_or_else(|| panic!("{reply}"))
        }
        Err((code, _)) => code.into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_says_who_a_client_is_and_what_it_gets() {
    let server = closed_server().await;
    let claims = json!({
        "sub": "42", "info": { "name": "Ann" }, "channels": ["news"],
        "exp": seconds_from_now(100),
    });
    let connect = json!({ "token": token(&claims) });
    let (mut client, result) = Client::connect_with(server.address(), connect).await;
    assert_eq!(result["expires"], true, "{result}");
    assert!((98..=100).contains(&result["ttl"].as_u64().unwrap()));
    assert_eq!(result["subs"], json!({ "news": {} }));
    assert_eq!(
        (&result["ping"], &result["pong"]),
        (&json!(25), &json!(true))
    );

    let publication = json!({ "channel": "news", "data": [1] });
    client.result("publish", publication).await;
    let push = client.push().await;
    let info = json!({ "user": "42", "client": result["client"], "conn_info": { "name": "Ann" } });
    assert_eq!(
        push,
        json!({ "channel": "news", "pub": { "data": [1], "info": info } })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_connections_without_a_good_token() {
    let server = closed_server().await;
    let good = token(&json!({ "sub": "42" }));
    let forged = format!("{}A", &good[..good.len() - 1]);
    let expired = token(&json!({ "sub": "42", "exp": seconds_from_now(-1) }));
    // The client is told to get a new one.
    assert_eq!(refusal(&server, &expired).await, 109);
    for ended in [
        json!({ "sub": "42", "exp": seconds_from_now(9), "expire_at": 1 }),
        json!({ "sub": "42", "subs": { "news": { "expire_at": 1 } } }),
    ] {
        assert_eq!(refusal(&server, &token(&ended)).await, 109);
    }
    let for_a_subscription = token(&json!({ "sub": "42", "channel": "news" }));
    assert_eq!(refusal(&server, "").await, 3501);
    for token in ["hunter2", &forged, &for_a_subscription] {
        assert_eq!(refusal(&server, token).await, 3500, "{token}");
    }
    let unknown_channel = token(&json!({ "sub": "42", "channels": ["unknown:1"] }));
    assert_eq!(refusal(&server, &unknown_channel).await, 102);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_token_extends_a_connection() {
    let server = closed_server().await;
    let of = |user: &str, exp: Option<i64>| {
        let mut claims = json!({ "sub": user, "info": exp });
        if let Some(exp) = exp {
            claims["exp"] = json!(exp);
        }
        json!({ "token": token(&claims) })
    };
    let soon = Some(seconds_from_now(50));
    let (mut client, _) = Client::connect_with(server.address(), of("42", soon)).await;
    let result = client
        .result("refresh", of("42", Some(seconds_from_now(200))))
        .await;
    assert!((198..=200).contains(&result["ttl"].as_u64().unwrap()));
    assert_eq!(client.result("refresh", of("42", None)).await, json!({}));

    let empty = json!({ "token": "" });
    let expired = of("42", Some(seconds_from_now(-1)));
    for (request, code) in [(of("7", None), 3500), (expired, 3005), (empty, 3501)] {
        let (mut client, _) = Client::connect_with(server.address(), of("42", soon)).await;
        client.send(json!({ "id": 2, "refresh": request })).await;
        assert_eq!(client.closed().await.0, code, "{request}");
    }
}

/// A token of user 42 for a channel.
fn channel_token(channel: &str, claims: Value) -> Value {
    let mut claims = claims;
    claims["sub"] = json!("42");
    claims["channel"] = json!(channel);
    json!({ "channel": channel, "token": token(&claims) })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_opens_a_channel() {
    let server = closed_server().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    let channel = json!({ "channel": "chat:1" });
    assert_eq!(client.error("subscribe", channel).await, 103);

    let claims = json!({
        "info": 7, "data": { "topic": "a" }, "exp": seconds_from_now(100),
    });
    let result = client
        .result("subscribe", channel_token("chat:1", claims))
        .await;
    assert_eq!(result["data"], json!({ "topic": "a" }));
    assert_eq!(result["expires"], true);

    let longer = channel_token("chat:1", json!({ "exp": seconds_from_now(200) }));
    let result = client.result("sub_refresh", longer).await;
    assert!((198..=200).contains(&result["ttl"].as_u64().unwrap()));
    let forever = channel_token("chat:1", json!({}));
    assert_eq!(client.result("sub_refresh", forever).await, json!({}));

    let not_subscribed = channel_token("news", json!({}));
    assert_eq!(client.error("sub_refresh", not_subscribed).await, 103);
    let expired = channel_token("news", json!({ "exp": seconds_from_now(-1) }));
    assert_eq!(client.error("subscribe", expired).await, 109);
    let ended = channel_token("news", json!({ "expire_at": 1 }));
    assert_eq!(client.error("subscribe", ended).await, 109);
    let invalid = json!({ "channel": "news", "token": "hunter2" });
    assert_eq!(client.error("subscribe", invalid).await, 103);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_token_changes_what_others_see() {
    let config = ServerConfig::new().set("NAMESPACES", "[default]\npresence = true");
    let server = config.start().await;
    let info = async || {
        let presence = server
            .result("presence", json!({ "channel": "news" }))
            .await;
        let clients = presence["presence"].as_object().unwrap();
        assert_eq!(clients.len(), 1);
        let info = clients.values().next().unwrap();
        (info["conn_info"].clone(), info["chan_info"].clone())
    };
    let named = |name: &str| json!({ "token": token(&json!({ "sub": "42", "info": name })) });
    let (mut client, _) = Client::connect_with(server.address(), named("Ann")).await;
    let request = channel_token("news", json!({ "info": "reader" }));
    client.result("subscribe", request).await;
    assert_eq!(info().await, (json!("Ann"), json!("reader")));
    client.result("refresh", named("Anna")).await;
    assert_eq!(info().await, (json!("Anna"), json!("reader")));
    let request = channel_token("news", json!({ "info": "writer" }));
    client.result("sub_refresh", request).await;
    assert_eq!(info().await, (json!("Anna"), json!("writer")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_for_something_else_ends_the_connection() {
    let server = closed_server().await;
    let expired = json!({ "exp": seconds_from_now(-1) });
    let mut of_another_channel = channel_token("weather", json!({}));
    of_another_channel["channel"] = json!("news");
    let of_another_user = token(&json!({ "sub": "7", "channel": "news" }));
    let of_another_user = json!({ "channel": "news", "token": of_another_user });
    for (method, request, code) in [
        ("subscribe", of_another_channel, 3500),
        ("subscribe", of_another_user.clone(), 3500),
        ("sub_refresh", of_another_user, 3500),
        (
            "sub_refresh",
            json!({ "channel": "news", "token": "hunter2" }),
            3500,
        ),
        ("sub_refresh", channel_token("news", expired), 3006),
    ] {
        let mut client = Client::connect_as(server.address(), "42").await;
        if method == "sub_refresh" {
            client
                .result("subscribe", channel_token("news", json!({})))
                .await;
        }
        client.send(json!({ "id": 9, method: request })).await;
        assert_eq!(client.closed().await.0, code, "{method} {request}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_not_refreshed_ends() {
    let config = ServerConfig::new().set("PING_INTERVAL_SECONDS", 60);
    let server = config.set("NAMESPACES", "[default]\n[chat]").start().await;
    let mut client = Client::connect_as(server.address(), "42").await;
    let forever = channel_token("chat:1", json!({}));
    client.result("subscribe", forever).await;
    let (mut expiring, end) = start_what_ends_soon(async |exp| {
        let mut expiring = Client::open(server.address()).await;
        let claims = json!({ "sub": "42", "exp": exp });
        let connect = json!({ "token": token(&claims) });
        expiring.try_result("connect", connect).await?;
        let request = channel_token("news", json!({ "exp": exp }));
        client.try_result("subscribe", request).await?;
        Ok((expiring, exp))
    })
    .await;

    // Clients get 25 seconds to refresh what has expired.
    let is_in_time = || (end + 25..end + 30).contains(&seconds_from_now(0));
    sleep(Duration::from_secs(20)).await;
    let subscription = async {
        let push = client.push().await;
        assert!(is_in_time());
        let reason = json!({ "code": 2501, "reason": "subscription expired" });
        assert_eq!(push, json!({ "channel": "news", "unsubscribe": reason }));
    };
    let connection = async {
        let expected = (3005, "connection expired".to_owned());
        assert_eq!(expiring.closed().await, expected);
        assert!(is_in_time());
    };
    tokio::join!(subscription, connection);
    server.publish("chat:1", 1).await;
    assert_eq!(client.publication().await.0, "chat:1");
}
