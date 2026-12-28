//! What replaces WebSocket where it does not work, and who may use any of them.

use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpSocket,
    time::{sleep, timeout},
};

use crate::support::{Client, PATIENCE, Server, ServerConfig, StreamClient, wait_until};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_can_do_without_websocket() {
    let server = ServerConfig::new().start().await;
    for is_sse in [false, true] {
        let mut client = StreamClient::connect(server.address(), is_sse).await;
        let news = json!({ "channel": "news" });
        let reply = client.call(2, "subscribe", news.clone()).await;
        assert_eq!(reply, json!({ "id": 2, "subscribe": {} }));
        // The data must not end a message of the transport early.
        let text = "a\n\nb\r\ndata: c";
        server.publish("news", text).await;
        let push = json!({ "push": { "channel": "news", "pub": { "data": text } } });
        assert_eq!(client.next().await, push);
        let mut other = Client::connect(server.address()).await;
        other.subscribe("news").await;
        for number in 0..100 {
            server.publish("news", number).await;
        }
        for number in 0..100 {
            assert_eq!(client.next().await["push"]["pub"]["data"], number);
        }

        let reply = client.call(3, "unsubscribe", news).await;
        assert_eq!(reply, json!({ "id": 3, "unsubscribe": {} }));
        assert_eq!(client.send(&json!({ "id": 4 })).await, 204);
        let reason = json!({ "code": 3501, "reason": "bad request" });
        assert_eq!(
            client.next().await,
            json!({ "push": { "disconnect": reason } })
        );
        assert_eq!(client.next_or_end().await, None);
        assert_eq!(client.send(&json!({ "id": 5, "rpc": {} })).await, 404);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_starts_with_connect() {
    let server = ServerConfig::new().start().await;
    let url = format!("http://{}/connection/http_stream", server.address());
    let http = reqwest::Client::new();
    let response = http.post(&url).body(r#"{"id":1,"rpc":{}}"#).send().await;
    let response = response.unwrap();
    // Otherwise it could be used for further requests, without a limit on their number.
    assert_eq!(response.headers()["connection"], "close");
    let text = response.text().await.unwrap();
    let reason = json!({ "code": 3501, "reason": "bad request" });
    let expected = json!({ "push": { "disconnect": reason } });
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), expected);

    // Protobuf has the length in front of each message: `{ id: 1, connect: {} }`.
    let request = http.post(&url).body(&b"\x04\x08\x01\x22\x00"[..]);
    let request = request.header("Content-Type", "application/octet-stream");
    let mut response = request.send().await.unwrap();
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    let chunk = response.chunk().await.unwrap().unwrap();
    // `{ id: 1, connect: { client: "…`, after two bytes for a length of more than 127.
    assert_eq!(&chunk[2..5], b"\x08\x01\x2a");
    assert_eq!(&chunk[6..8], b"\x0a\x24");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_requests_that_fit_no_connection() {
    let server = ServerConfig::new()
        .on_one_node()
        .set("MAX_MESSAGE_BYTES", 1000)
        .start()
        .await;
    let client = StreamClient::connect(server.address(), false).await;
    let command = json!({ "id": 2, "rpc": {} });
    let mut stranger = StreamClient::connect(server.address(), false).await;
    stranger.pretend_to_be(&client);
    assert_eq!(stranger.send(&command).await, 404);

    let status = async |method: Method, path: &str, body: String| {
        let url = format!("http://{}{path}", server.address());
        let request = reqwest::Client::new().request(method, url).body(body);
        request.send().await.unwrap().status().as_u16()
    };
    let large = "a".repeat(1001);
    let unknown = json!({ "node": "a", "session": "b", "data": "{}" }).to_string();
    for (method, path, body, expected) in [
        (Method::POST, "/emulation", "{", 400),
        (Method::POST, "/emulation", &*unknown, 404),
        (Method::POST, "/connection/http_stream", &*large, 413),
        (Method::GET, "/connection/http_stream", "", 405),
        (Method::GET, "/connection/sse", "", 400),
        (Method::POST, "/connection/sse", "", 405),
        // Anybody can make a browser open this, so it may only connect.
        (Method::GET, "/connection/sse?cf_connect={}%0A{}", "", 400),
    ] {
        let actual = status(method, path, body.to_owned()).await;
        assert_eq!(actual, expected, "{path} {body:.20}");
    }
    let too_large = json!({ "id": 2, "rpc": { "data": large } });
    assert_eq!(client.send(&too_large).await, 413);
    assert_eq!(client.send(&command).await, 204);
}

/// The network takes some output for a client that does not read. The rest waits in the server,
/// where it must not stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_does_not_read_is_cut_off() {
    let server = ServerConfig::new()
        .on_one_node()
        .set("PING_INTERVAL_SECONDS", 2)
        .set("PONG_TIMEOUT_SECONDS", 1)
        .set("MAX_WAITING_BYTES", 20_000_000)
        .start()
        .await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let address = server.address().parse().unwrap();
    let mut client = socket.connect(address).await.unwrap();
    let body = "{\"id\":1,\"connect\":{}}\n{\"id\":2,\"subscribe\":{\"channel\":\"news\"}}";
    let request = format!(
        "POST /connection/http_stream HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let is_subscribed = async || {
        let channels = server.result("channels", json!({})).await;
        channels["channels"]["news"].is_object()
    };
    wait_until("subscribed", &is_subscribed).await;
    let (mut count, bytes) = (0, 400_000);
    while is_subscribed().await {
        assert!(count < 1000, "it is not cut off");
        server.publish("news", "a".repeat(bytes)).await;
        count += 1;
    }
    // It has some time for the last messages, and counts until then.
    assert_eq!(connections(&server).await, 1);
    wait_until("gone", async || connections(&server).await == 0).await;
    let mut output = Vec::new();
    let _ = timeout(PATIENCE, client.read_to_end(&mut output))
        .await
        .unwrap();
    assert!(output.len() < count * bytes, "it got everything");
}

/// Its answers to pings come in requests of their own, so they do not show that it has read one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_must_read_its_pings() {
    let namespaces = "[default]
        read_history = \"everyone\"
        history_size = 20
        history_ttl = \"60s\"";
    let server = ServerConfig::new()
        .set("NAMESPACES", namespaces)
        .set("PING_INTERVAL_SECONDS", 2)
        .set("PONG_TIMEOUT_SECONDS", 1)
        .set("MAX_WAITING_BYTES", 20_000_000)
        .start()
        .await;
    for _ in 0..20 {
        server.publish("news", "a".repeat(500_000)).await;
    }
    let client = StreamClient::connect(server.address(), false).await;
    let everything = json!({ "channel": "news", "limit": -1 });
    for id in 2..4 {
        let history = json!({ "id": id, "history": everything });
        assert_eq!(client.send(&history).await, 204);
    }
    let start = Instant::now();
    wait_until("disconnected", async || {
        client.send(&json!({})).await == 404
    })
    .await;
    assert!(start.elapsed() > Duration::from_secs(1));
}

/// Much is on its way to it all the time, so it never has read everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_reads_slowly_stays() {
    const CHANNELS: usize = 100;
    let namespaces = "[default]
        subscribe = \"everyone\"
        history_size = 1
        history_ttl = \"60s\"";
    let server = ServerConfig::new()
        .set("NAMESPACES", namespaces)
        .set("PING_INTERVAL_SECONDS", 2)
        .set("PONG_TIMEOUT_SECONDS", 1)
        .start()
        .await;
    for number in 0..CHANNELS {
        server
            .publish(&number.to_string(), "a".repeat(300_000))
            .await;
    }
    let mut client = StreamClient::connect(server.address(), false).await;
    for number in 0..CHANNELS {
        let recover =
            json!({ "channel": number.to_string(), "recover": true, "offset": 0, "epoch": "" });
        let command = json!({ "id": 2 + number, "subscribe": recover });
        assert_eq!(client.send(&command).await, 204);
    }
    let mut count = 0;
    while count < CHANNELS {
        let message = client.next().await;
        if message == json!({}) {
            assert_eq!(client.send(&json!({})).await, 204);
        } else {
            assert_eq!(
                message["subscribe"]["recovered"],
                true,
                "{:.200}",
                message.to_string()
            );
            count += 1;
            sleep(Duration::from_millis(60)).await;
        }
    }
}

async fn connections(server: &Server) -> u64 {
    let info = server.result("info", json!({})).await;
    let nodes = info["nodes"].as_array().unwrap().iter();
    nodes
        .map(|node| node["num_clients"].as_u64().unwrap())
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notices_that_a_client_is_gone() {
    let server = ServerConfig::new().start().await;
    let mut clients = Vec::new();
    for number in 0..10 {
        clients.push(StreamClient::connect(server.address(), number % 2 == 0).await);
    }
    // Each node knows the numbers of the others with a delay.
    wait_until("connected", async || connections(&server).await == 10).await;
    drop(clients);
    let start = Instant::now();
    wait_until("gone", async || connections(&server).await == 0).await;
    // Long before a ping would find out.
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_known_origins_may_connect() {
    let origins = "https://app.example https://*.shop.example";
    let server = ServerConfig::new()
        .set("ALLOWED_ORIGINS", origins)
        .start()
        .await;
    let http = reqwest::Client::new();
    let url = |path: &str| format!("http://{}{path}", server.address());
    let connect = json!({ "id": 1, "connect": {} }).to_string();
    for (origin, is_allowed) in [
        ("https://app.example", true),
        ("https://eu.shop.example", true),
        ("https://evil.example", false),
        ("http://app.example", false),
        ("null", false),
    ] {
        let handshake = http
            .get(url("/connection/websocket"))
            .header("Origin", origin)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
        let expected = if is_allowed { 101 } else { 403 };
        assert_eq!(
            handshake.send().await.unwrap().status(),
            expected,
            "{origin}"
        );

        let stream = http.post(url("/connection/http_stream"));
        let stream = stream.header("Origin", origin).body(connect.clone());
        let response = stream.send().await.unwrap();
        let expected = if is_allowed { 200 } else { 403 };
        assert_eq!(response.status(), expected, "{origin}");
        // The browser shows the answer to the page only with this.
        let shown_to = response.headers().get("access-control-allow-origin");
        let shown_to = shown_to.map(|value| value.to_str().unwrap());
        assert_eq!(shown_to, is_allowed.then_some(origin));

        let preflight = http.request(Method::OPTIONS, url("/emulation"));
        let preflight = preflight
            .header("Origin", origin)
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "content-type");
        let response = preflight.send().await.unwrap();
        let expected = if is_allowed {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(response.status(), expected, "{origin}");
        if is_allowed {
            assert_eq!(
                response.headers()["access-control-allow-headers"],
                "content-type"
            );
        }
    }
    // Only browsers send an origin.
    Client::connect(server.address()).await;
}

/// A proxy need not know which of several nodes has the connection of a client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_reach_a_connection_through_any_node() {
    let server = ServerConfig::new().start().await;
    let mut client = StreamClient::connect(server.address(), false).await;
    for id in 2..6 {
        client.send_to(server.address());
        let channel = json!({ "channel": format!("room{id}") });
        let reply = client.call(id, "subscribe", channel).await;
        assert_eq!(reply["id"], id, "{reply}");
        assert!(reply["subscribe"].is_object(), "{reply}");
    }
}
