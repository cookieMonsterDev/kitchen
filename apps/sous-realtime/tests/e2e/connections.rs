//! How connections start and end.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
    time::{sleep, timeout},
};
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    },
};

use crate::support::{API_KEY, Client, PATIENCE, ServerConfig, StreamClient, allow_open_files};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_starts_with_connect() {
    let server = ServerConfig::new().start().await;

    let mut client = Client::open(server.address()).await;
    client
        .send(json!({ "id": 1, "subscribe": { "channel": "news" } }))
        .await;
    assert_eq!(client.closed().await, (3501, "bad request".to_owned()));

    let mut client = Client::open(server.address()).await;
    let reply = client.call("connect", json!({})).await;
    assert_eq!(reply["connect"]["ping"], 25);
    assert_eq!(reply["connect"]["pong"], true);
    client.send(json!({ "id": 2, "connect": {} })).await;
    assert_eq!(client.closed().await, (3501, "bad request".to_owned()));
}

/// The checks for `connect` would otherwise open the way for the other request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_can_come_in_the_same_command_as_connect() {
    let namespaces = "[default]
        subscribe = \"users\"
        publish = \"everyone\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    let server = config.set("ALLOW_ANONYMOUS", false).start().await;
    let mut reader = Client::connect_as(server.address(), "42").await;
    reader.subscribe("news").await;
    let publication = json!({ "channel": "news", "data": "forged" });
    let command = json!({ "id": 1, "connect": {}, "publish": publication });
    let mut stranger = Client::open(server.address()).await;
    stranger.send(command.clone()).await;
    assert_eq!(stranger.closed().await, (3501, "bad request".to_owned()));

    // Anybody can make a browser open this with the cookies of the user.
    let url = format!("http://{}/connection/sse", server.address());
    let url = Url::parse_with_params(&url, [("cf_connect", command.to_string())]).unwrap();
    let answer = reqwest::get(url).await.unwrap().text().await.unwrap();
    assert!(answer.contains("3501"), "{answer}");
    server.publish("news", "real").await;
    assert_eq!(reader.publication().await.1, "real");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_cannot_be_read_ends_the_connection() {
    let server = ServerConfig::new().start().await;
    for text in [
        "{",
        "[]",
        "{\"id\":1} x",
        "{\"id\":1}",
        "{\"subscribe\":{\"channel\":\"news\"}}",
        "{\"id\":\"one\",\"connect\":{}}",
        "{\"id\":1,\"unsubscribe\":{\"channel\":\"news\"},\"rpc\":{}}",
    ] {
        let mut client = Client::connect(server.address()).await;
        client.send_text(text).await;
        let expected = (3501, "bad request".to_owned());
        assert_eq!(client.closed().await, expected, "{text}");
    }

    let mut client = Client::connect(server.address()).await;
    client.send_text("x".repeat(64 * 1024 + 1)).await;
    assert_eq!(client.closed().await.0, 1009);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_clients_that_answer_stay_connected() {
    let config = ServerConfig::new()
        .set("CONNECT_TIMEOUT_SECONDS", 5)
        .set("PING_INTERVAL_SECONDS", 2)
        .set("PONG_TIMEOUT_SECONDS", 1);
    let server = config.start().await;
    let mut silent = Client::open(server.address()).await;
    let mut ignoring = Client::connect(server.address()).await;
    let mut answering = Client::connect(server.address()).await;

    let start = Instant::now();
    assert_eq!(answering.next().await, json!({}));
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "the ping interval counts from `connect`"
    );
    answering.send(json!({})).await;
    assert_eq!(ignoring.next().await, json!({}));
    assert_eq!(ignoring.closed().await, (3012, "no pong".to_owned()));
    // The next ping comes, so the connection has outlived the answer to the first.
    assert_eq!(answering.next().await, json!({}));
    assert_eq!(silent.closed().await, (3502, "stale".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_may_come_in_fragments_with_a_ping_between_them() {
    let server = ServerConfig::new().start().await;
    let mut client = Client::open(server.address()).await;
    let part = |text: &'static str, op_code, is_final| {
        Message::Frame(Frame::message(text, OpCode::Data(op_code), is_final))
    };
    for message in [
        part(r#"{"id":1,"#, Data::Text, false),
        Message::Ping("are you there".into()),
        part(r#""connect":"#, Data::Continue, false),
        part("{}}", Data::Continue, true),
    ] {
        client.stream.send(message).await.unwrap();
    }
    let pong = client.stream.next().await.unwrap().unwrap();
    assert_eq!(pong, Message::Pong("are you there".into()));
    assert_eq!(client.next().await["id"], 1);
}

/// Otherwise its commands would fill the memory of the server with replies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_read_from_a_client_that_does_not_read() {
    let server = ServerConfig::new().start().await;
    let mut client = Client::connect(server.address()).await;
    let unknown = r#"{"id":9,"subscribe":{"channel":"unknown:1"}}"#;
    let commands = vec![unknown; 1000].join("\n");
    let send_forever = async {
        loop {
            client.send_text(commands.as_str()).await;
        }
    };
    assert!(
        timeout(Duration::from_secs(1), send_forever).await.is_err(),
        "the server reads without end"
    );
    Client::connect(server.address()).await;
}

/// The server reads nothing while the connection is full, and so not the answer to its ping.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_reads_a_large_message_slowly_is_not_disconnected() {
    let config = ServerConfig::new()
        .set("PING_INTERVAL_SECONDS", 3)
        .set("PONG_TIMEOUT_SECONDS", 2);
    let server = config.start().await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(8 * 1024).unwrap();
    let stream = socket.connect(server.address().parse().unwrap()).await;
    let mut client = Client::open_on(stream.unwrap(), server.address()).await;
    client.call("connect", json!({})).await;
    client.subscribe("news").await;

    let large = "x".repeat(1_900_000);
    let publication = json!({ "channel": "news", "data": large });
    assert_eq!(client.next().await, json!({}));
    // This has to fill the connection in time for the answer.
    server.call("publish", publication).await;
    client.send(json!({})).await;
    // The next ping has to wait behind more than what may wait for a client.
    sleep(Duration::from_millis(3300)).await;
    assert_eq!(client.publication().await.1, large);
    let read = Instant::now();
    // It comes right behind that and not with the one after it, because clients reconnect when a
    // ping is late.
    assert_eq!(client.next().await, json!({}));
    assert!(read.elapsed() < Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_sends_without_a_pause_does_not_delay_others() {
    let server = ServerConfig::new().set("WORKERS", 1).start().await;
    let mut other = Client::connect(server.address()).await;
    let mut busy = Client::connect(server.address()).await;
    // The server ignores these, so nothing slows down the client that sends them.
    let commands = vec![r#"{"send":{}}"#; 5000].join("\n");
    let flood = tokio::spawn(async move {
        loop {
            busy.send_text(commands.as_str()).await;
        }
    });
    let mut times = Vec::new();
    for _ in 0..15 {
        let start = Instant::now();
        other.call("rpc", json!({})).await;
        times.push(start.elapsed());
    }
    assert!(!flood.is_finished());
    times.sort();
    // It is about as long as the server needs for one message of the other client. When that
    // client had 60 turns before this one, it was more than 200 ms.
    assert!(times[7] < Duration::from_millis(100), "{times:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strangers_do_not_keep_others_out() {
    allow_open_files();
    let server = ServerConfig::new()
        .on_one_node()
        .set("WORKERS", 1)
        .start()
        .await;
    let body = r#"{"channel":"news","data":1}"#;
    let publication = format!(
        "POST /api/publish HTTP/1.1\r\nHost: test\r\nX-API-Key: {API_KEY}\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    let (start, rest) = publication.split_at(publication.len() - 5);
    let mut backend = TcpStream::connect(server.address()).await.unwrap();
    backend.write_all(start.as_bytes()).await.unwrap();
    let mut strangers = Vec::new();
    for number in 0..1100 {
        let mut stream = TcpStream::connect(server.address()).await.unwrap();
        // Some send nothing, and some a request for which nobody has to be known.
        if number % 2 == 0 {
            let request = b"GET /health/live HTTP/1.1\r\nHost: test\r\n\r\n";
            stream.write_all(request).await.unwrap();
        }
        strangers.push(stream);
    }
    assert_eq!(server.status("/health/live").await, Some(200));
    Client::connect(server.address()).await;
    // The first ones had to make room.
    for stranger in &mut strangers[..2] {
        let mut answer = Vec::new();
        let end = timeout(PATIENCE, stranger.read_to_end(&mut answer)).await;
        assert!(end.is_ok(), "it is still connected");
    }
    // The key of the backend was enough to know it.
    backend.write_all(rest.as_bytes()).await.unwrap();
    let mut answer = [0; 1024];
    let len = backend.read(&mut answer).await.unwrap();
    let answer = String::from_utf8_lossy(&answer[..len]);
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
}

/// The connections for the requests of a stream do not count as clients.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_cannot_keep_any_number_of_connections_for_requests() {
    allow_open_files();
    let server = ServerConfig::new()
        .on_one_node()
        .set("WORKERS", 1)
        .start()
        .await;
    let client = StreamClient::connect(server.address(), false).await;
    let pong = client.message(&json!({}));
    let request = format!(
        "POST /emulation HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n\r\n{pong}",
        pong.len(),
    );
    let mut streams = Vec::new();
    for _ in 0..1100 {
        let mut stream = TcpStream::connect(server.address()).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = [0; 1024];
        let len = stream.read(&mut answer).await.unwrap();
        assert!(answer[..len].starts_with(b"HTTP/1.1 204 "));
        streams.push(stream);
    }
    let end = timeout(PATIENCE, streams[0].read(&mut [0])).await;
    assert_eq!(end.expect("it ends").unwrap(), 0);
    // The newest one still works, and the client did not notice anything.
    let newest = streams.last_mut().unwrap();
    newest.write_all(request.as_bytes()).await.unwrap();
    assert!(newest.read(&mut [0; 1024]).await.unwrap() > 0);
    assert_eq!(client.send(&json!({})).await, 204);
}

/// As a proxy does that keeps its connections to the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_websocket_may_start_on_a_connection_with_earlier_requests() {
    let server = ServerConfig::new().start().await;
    let mut stream = TcpStream::connect(server.address()).await.unwrap();
    let not_a_handshake = "GET /connection/websocket HTTP/1.1\r\nHost: test\r\n\r\n";
    for (request, status) in [
        ("GET /health/live HTTP/1.1\r\nHost: test\r\n\r\n", "200"),
        (not_a_handshake, "400"),
    ] {
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = [0; 1024];
        let len = stream.read(&mut answer).await.unwrap();
        let answer = String::from_utf8_lossy(&answer[..len]);
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status} ")),
            "{answer}"
        );
    }
    let mut client = Client::open_on(stream, server.address()).await;
    let reply = client.call("connect", json!({})).await;
    assert!(reply["connect"].is_object(), "{reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_without_a_ping_means_nothing_except_before_connect() {
    let server = ServerConfig::new().start().await;
    let mut client = Client::connect(server.address()).await;
    client.send(json!({})).await;
    client.subscribe("news").await;

    let mut client = Client::open(server.address()).await;
    client.send(json!({})).await;
    assert_eq!(client.closed().await, (3501, "bad request".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_tells_clients_to_come_back() {
    let server = ServerConfig::new().start().await;
    let mut client = Client::connect(server.address()).await;
    let stopped = tokio::task::spawn_blocking(move || server.stop());
    assert_eq!(client.closed().await, (3001, "shutdown".to_owned()));
    drop(client);
    assert!(stopped.await.unwrap() < Duration::from_secs(5));
}
