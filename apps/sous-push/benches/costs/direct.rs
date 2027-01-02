//! Statement cost checks for `direct` (Phase 5D).
//!
//! Turning on `[<app>.direct]`—even with live WebSocket connections open—must add zero database
//! statements to APNs/FCM/Web Push sending, and when `direct` is off `socket_connections` must
//! never be queried.

use std::time::Duration;

use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::sleep,
};

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of, cost_of_feature,
    support::{
        ALL_EVENTS, ANN, Database, Feature, Providers, ServerConfig, WebhookReceiver, client_token,
        direct_device, ipad, message_to,
    },
};

/// Minimal WebSocket upgrade to keep an idle direct socket open during APNs cost measurement.
async fn open_idle_socket(base_url: &str, user: &str, device: &str) -> TcpStream {
    let host_port = base_url
        .strip_prefix("http://")
        .expect("e2e server uses http://");
    let mut stream = TcpStream::connect(host_port).await.unwrap();
    let mut nonce = [0u8; 16];
    fastrand::fill(&mut nonce);
    let key = BASE64_STANDARD.encode(nonce);
    let token = client_token(user, json!({ "device": device, "can": ["socket"] }));
    let request = format!(
        "GET /v1/client/socket HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {token}\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::with_capacity(256);
    loop {
        let mut chunk = [0u8; 256];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "server closed before 101");
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(&buf).unwrap();
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            return stream;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apns_message_costs_the_same_with_direct_sockets_open() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    // Open several idle direct WebSockets and wait for their connect writes to settle.
    let mut open = Vec::new();
    for i in 0..5 {
        let user = format!("cost-socket-{i}");
        api.register(&user, "linux-1", &direct_device()).await;
        open.push(open_idle_socket(&server.url, &user, "linux-1").await);
    }
    sleep(Duration::from_millis(200)).await;

    // Register an APNs device and warm up.
    api.register(ANN, "phone", &ipad(1)).await;
    cost_of(1, &server, &receiver).await;

    // Measure statements of one plain APNs message while sockets remain open.
    let stmts = cost_of(1, &server, &receiver).await;
    let socket_queries = stmts
        .iter()
        .filter(|stmt| stmt.contains("socket_connections"))
        .count();
    assert_eq!(socket_queries, 0, "{stmts:#?}");
    assert!(
        stmts.len() <= STATEMENTS_OF_ONE_MESSAGE,
        "APNs message with open direct sockets must stay <= {STATEMENTS_OF_ONE_MESSAGE} statements, got {}:\n{stmts:#?}",
        stmts.len()
    );

    drop(open);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_off_never_queries_socket_connections() {
    let stmts = cost_of_feature(Feature::Templates, 1, |api| async move {
        api.post("/v1/apps/shop/messages", &message_to(ANN))
            .await
            .expect(202);
    })
    .await;

    let socket_queries = stmts
        .iter()
        .filter(|stmt| stmt.contains("socket_connections"))
        .count();
    assert_eq!(
        socket_queries, 0,
        "socket_connections must never be touched when direct is off:\n{stmts:#?}"
    );
}
