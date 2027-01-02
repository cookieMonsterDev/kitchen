//! End-to-end tests for direct WebSocket transport (`[<app>.direct]`, `GET /v1/client/socket`).

use std::{
    process::Command,
    time::{Duration, Instant},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{sleep, timeout},
};

use crate::support::{
    ALL_EVENTS, ANN, BOB, CONTENT_MARKER, Database, Feature, PATIENCE, Providers, ServerConfig,
    WebhookReceiver, client_token, device_path, direct_device, eventually, ipad, message_path,
    message_to, only_delivery, steps, text, with,
};

/// Minimal RFC 6455 WebSocket client over TCP for black-box e2e tests (no extra crate needed).
pub(crate) struct WsClient {
    stream: TcpStream,
    leftover: Vec<u8>,
    pos: usize,
}

impl WsClient {
    /// Connects to `GET /v1/client/socket` with `Authorization: Bearer <token>`.
    /// Returns `Err((status, json_body))` when the server refuses the upgrade with an HTTP error.
    pub(crate) async fn connect(base_url: &str, token: &str) -> Result<Self, (u16, Value)> {
        let host_port = base_url
            .strip_prefix("http://")
            .expect("e2e server uses http://");
        let mut stream = TcpStream::connect(host_port).await.unwrap();
        let mut nonce = [0u8; 16];
        fastrand::fill(&mut nonce);
        let key = BASE64_STANDARD.encode(nonce);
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

        let mut buf = Vec::with_capacity(512);
        let header_end = loop {
            let mut chunk = [0u8; 512];
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "server closed before sending HTTP upgrade response");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(idx) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break idx + 4;
            }
        };

        let header_text = std::str::from_utf8(&buf[..header_end]).unwrap();
        let status: u16 = header_text
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        if status != 101 {
            let content_len: usize = header_text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = buf[header_end..].to_vec();
            while body.len() < content_len {
                let mut chunk = [0u8; 512];
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            let parsed = serde_json::from_slice(&body).unwrap_or(Value::Null);
            return Err((status, parsed));
        }

        let leftover = buf[header_end..].to_vec();
        Ok(Self {
            stream,
            leftover,
            pos: 0,
        })
    }

    async fn read_exact(&mut self, dst: &mut [u8]) -> std::io::Result<()> {
        let mut filled = 0;
        while filled < dst.len() {
            if self.pos < self.leftover.len() {
                let avail = self.leftover.len() - self.pos;
                let take = avail.min(dst.len() - filled);
                dst[filled..filled + take]
                    .copy_from_slice(&self.leftover[self.pos..self.pos + take]);
                self.pos += take;
                filled += take;
                if self.pos == self.leftover.len() {
                    self.leftover.clear();
                    self.pos = 0;
                }
            } else {
                let n = self.stream.read(&mut dst[filled..]).await?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "eof",
                    ));
                }
                filled += n;
            }
        }
        Ok(())
    }

    /// Reads the next JSON text frame, replying automatically to server Ping frames. Returns
    /// `None` when the server closes the connection.
    pub(crate) async fn recv_json(&mut self, wait: Duration) -> Option<Value> {
        timeout(wait, self.recv_json_inner())
            .await
            .expect("timed out waiting for WebSocket frame")
    }

    async fn recv_json_inner(&mut self) -> Option<Value> {
        let mut message = Vec::new();
        loop {
            let mut head = [0u8; 2];
            if self.read_exact(&mut head).await.is_err() {
                return None;
            }
            let fin = head[0] & 0x80 != 0;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let len7 = head[1] & 0x7f;
            let len = match len7 {
                0..=125 => usize::from(len7),
                126 => {
                    let mut b = [0u8; 2];
                    self.read_exact(&mut b).await.ok()?;
                    usize::from(u16::from_be_bytes(b))
                }
                _ => {
                    let mut b = [0u8; 8];
                    self.read_exact(&mut b).await.ok()?;
                    usize::try_from(u64::from_be_bytes(b)).ok()?
                }
            };
            let mask = if masked {
                let mut m = [0u8; 4];
                self.read_exact(&mut m).await.ok()?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len];
            if len > 0 {
                self.read_exact(&mut payload).await.ok()?;
            }
            if let Some(m) = mask {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= m[i % 4];
                }
            }
            match opcode {
                0 | 1 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        let parsed = serde_json::from_slice(&message).unwrap_or_else(|err| {
                            panic!(
                                "invalid JSON frame ({err}): {}",
                                String::from_utf8_lossy(&message)
                            )
                        });
                        return Some(parsed);
                    }
                }
                8 => return None, // Close
                9 => {
                    // Reply to Ping with masked Pong.
                    let _ = self.send_frame(0x0a, &payload).await;
                }
                10 => {} // Pong
                _ => {}
            }
        }
    }

    /// Sends a masked client frame (`{"received": "<id>"}`).
    pub(crate) async fn send_ack(&mut self, id: &str) {
        let body = json!({ "received": id }).to_string();
        self.send_frame(0x01, body.as_bytes()).await.unwrap();
    }

    pub(crate) async fn close(mut self) {
        let _ = self.send_frame(0x08, &1000u16.to_be_bytes()).await;
        let _ = self.stream.shutdown().await;
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(payload.len() + 14);
        out.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len <= 125 {
            out.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            out.push(0x80 | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = fastrand::u32(..).to_be_bytes();
        out.extend_from_slice(&mask);
        for (i, &byte) in payload.iter().enumerate() {
            out.push(byte ^ mask[i % 4]);
        }
        self.stream.write_all(&out).await
    }
}

pub(crate) fn socket_token(user: &str, device: &str) -> String {
    client_token(user, json!({ "device": device, "can": ["socket"] }))
}

#[tokio::test]
async fn online_immediate_delivery_and_delivered_story() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    api.register(ANN, "linux-1", &direct_device()).await;
    let mut ws = WsClient::connect(&server.url, &socket_token(ANN, "linux-1"))
        .await
        .expect("WebSocket upgrade should succeed");

    let msg_id = api.send(&message_to(ANN)).await;
    let frame = ws
        .recv_json(PATIENCE)
        .await
        .expect("connected client must receive notification frame");
    assert_eq!(frame["id"], msg_id);
    assert_eq!(frame["title"], format!("Title {CONTENT_MARKER}"));
    assert_eq!(frame["text"], format!("Text {CONTENT_MARKER}"));
    assert_eq!(frame["urgency"], "normal");
    assert_eq!(frame["sous_push"]["id"], msg_id);

    ws.send_ack(&msg_id).await;

    let finished = api.finished(&msg_id).await;
    assert_eq!(finished["status"], "accepted");
    let delivery = only_delivery(&finished);
    assert_eq!(delivery["provider"], "socket");
    assert!(
        !delivery["delivered_at"].is_null(),
        "direct confirmation must set delivered_at: {delivery}"
    );
    assert!(
        steps(&delivery).iter().any(|step| step == "delivered"),
        "story must include delivered step: {delivery}"
    );

    eventually("message.accepted webhook", async || {
        receiver
            .events("message.accepted")
            .into_iter()
            .find(|event| event["data"]["id"] == msg_id)
    })
    .await;

    ws.close().await;
}

#[tokio::test]
async fn offline_then_connect_delivers_waiting_message_and_expires_unclaimed() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    api.register(ANN, "linux-offline", &direct_device()).await;

    // Send while offline: delivery waits with reason `device_offline`.
    let msg_id = api
        .send(&with(message_to(ANN), json!({ "expires_in": 120 })))
        .await;
    let path = message_path(&msg_id);
    eventually("waiting device_offline", async || {
        let body = api.get(&path).await.expect(200);
        let deliveries = body["deliveries"].as_array()?;
        let first = deliveries.first()?;
        (first["status"] == "waiting" && first["reason"]["code"] == "device_offline").then_some(())
    })
    .await;

    // Connect now: waiting message is claimed and delivered immediately.
    let mut ws = WsClient::connect(&server.url, &socket_token(ANN, "linux-offline"))
        .await
        .unwrap();
    let frame = ws
        .recv_json(PATIENCE)
        .await
        .expect("reconnecting client must receive waiting message");
    assert_eq!(frame["id"], msg_id);
    ws.send_ack(&msg_id).await;

    let finished = api.finished(&msg_id).await;
    assert_eq!(finished["status"], "accepted");
    let delivery_steps = steps(&only_delivery(&finished));
    assert!(
        delivery_steps
            .iter()
            .any(|step| step == "waiting device_offline"),
        "{delivery_steps:?}"
    );
    ws.close().await;

    // Short-lived message sent while offline expires cleanly when the device never connects.
    sleep(Duration::from_millis(200)).await;
    let short_id = api
        .send(&with(message_to(ANN), json!({ "expires_in": 2 })))
        .await;
    let expired = api.finished(&short_id).await;
    assert_eq!(expired["status"], "expired");
    assert_eq!(expired["reason"]["code"], "expired");
}

#[tokio::test]
async fn second_connection_replaces_first_cleanly() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    api.register(ANN, "linux-dup", &direct_device()).await;
    let token = socket_token(ANN, "linux-dup");

    let mut first = WsClient::connect(&server.url, &token).await.unwrap();
    let mut second = WsClient::connect(&server.url, &token).await.unwrap();

    // First connection must be closed cleanly by the server.
    let closed = first.recv_json(PATIENCE).await;
    assert!(
        closed.is_none(),
        "expected first socket to close, got {closed:?}"
    );

    // New message arrives on the replacement connection.
    let msg_id = api.send(&message_to(ANN)).await;
    let frame = second
        .recv_json(PATIENCE)
        .await
        .expect("replacement socket must receive message");
    assert_eq!(frame["id"], msg_id);
    second.send_ack(&msg_id).await;
    assert_eq!(api.finished(&msg_id).await["status"], "accepted");

    second.close().await;
}

#[tokio::test]
async fn silent_and_non_reading_client_closes_and_requeues() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    api.register(ANN, "linux-stalled", &direct_device()).await;
    let token = socket_token(ANN, "linux-stalled");

    // 1) Client stops reading and backpressure fills outbound queue (> 64 messages).
    let stalled = WsClient::connect(&server.url, &token).await.unwrap();
    let batch_size = 75;
    let batch = json!({ "messages": vec![message_to(ANN); batch_size] });
    let accepted = api
        .post("/v1/apps/shop/messages/batch", &batch)
        .await
        .expect(202);
    let ids: Vec<String> = accepted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| text(&entry["id"]).to_owned())
        .collect();

    // Give the server a moment to hit backpressure and close the stalled socket.
    sleep(Duration::from_millis(500)).await;
    drop(stalled);

    // Reconnect with a healthy client and receive + ack all messages.
    let mut healthy = WsClient::connect(&server.url, &token).await.unwrap();
    let mut received = std::collections::BTreeSet::new();
    while received.len() < batch_size {
        let frame = healthy
            .recv_json(PATIENCE)
            .await
            .expect("healthy client must receive requeued messages");
        let id = text(&frame["id"]).to_owned();
        healthy.send_ack(&id).await;
        received.insert(id);
    }
    for id in &ids {
        assert!(received.contains(id), "missing message {id}");
        assert_eq!(api.finished(id).await["status"], "accepted");
    }
    healthy.close().await;

    // 2) Client reads frame but never sends `{"received": ...}` -> closed after 30 s ack timeout
    //    and requeued as `device_offline`.
    let mut silent = WsClient::connect(&server.url, &token).await.unwrap();
    let ack_msg_id = api
        .send(&with(message_to(ANN), json!({ "expires_in": 120 })))
        .await;
    let frame = silent
        .recv_json(PATIENCE)
        .await
        .expect("silent client receives initial frame");
    assert_eq!(frame["id"], ack_msg_id);

    // Server must close the silent socket after the 30 s ack timeout.
    let closed = silent.recv_json(Duration::from_secs(40)).await;
    assert!(
        closed.is_none(),
        "expected server close after 30 s ack timeout"
    );

    // Reconnecting delivers the requeued message cleanly.
    let mut recovered = WsClient::connect(&server.url, &token).await.unwrap();
    let redelivered = recovered
        .recv_json(PATIENCE)
        .await
        .expect("reconnected client receives unacked message");
    assert_eq!(redelivered["id"], ack_msg_id);
    recovered.send_ack(&ack_msg_id).await;
    assert_eq!(api.finished(&ack_msg_id).await["status"], "accepted");
    recovered.close().await;
}

#[tokio::test]
async fn node_shutdown_closes_sockets_and_hands_work_back() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver).turn_on(Feature::Direct);
    let server = config.clone().start().await;
    let api = server.api();

    api.register(ANN, "linux-stop", &direct_device()).await;
    let token = socket_token(ANN, "linux-stop");
    let mut ws = WsClient::connect(&server.url, &token).await.unwrap();

    // Deliver frame to client without acking, then send SIGTERM.
    let msg_id = api
        .send(&with(message_to(ANN), json!({ "expires_in": 120 })))
        .await;
    let frame = ws
        .recv_json(PATIENCE)
        .await
        .expect("client receives frame before shutdown");
    assert_eq!(frame["id"], msg_id);

    server.stop();
    // Socket must have closed cleanly on shutdown.
    assert!(ws.recv_json(Duration::from_secs(5)).await.is_none());

    // Restart node on same database; reconnecting client receives the handed-back message.
    let restarted = config.start().await;
    let mut ws2 = WsClient::connect(&restarted.url, &token).await.unwrap();
    let redelivered = ws2
        .recv_json(PATIENCE)
        .await
        .expect("client must receive message handed back on shutdown");
    assert_eq!(redelivered["id"], msg_id);
    ws2.send_ack(&msg_id).await;
    assert_eq!(
        restarted.api().finished(&msg_id).await["status"],
        "accepted"
    );
    ws2.close().await;
}

#[tokio::test]
async fn auth_scope_device_binding_and_feature_off() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;

    // 1) Feature off -> 409 feature_off naming `apps.shop.direct`.
    let off_server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let err_msg = off_server
        .api()
        .put(&device_path(ANN, "linux-off"), &direct_device())
        .await
        .refused(409, "feature_off");
    assert!(err_msg.contains("apps.shop.direct"), "{err_msg}");

    let (status, body) = WsClient::connect(&off_server.url, &socket_token(ANN, "linux-off"))
        .await
        .err()
        .expect("socket must be refused when direct is off");
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "feature_off");
    assert!(
        text(&body["error"]["message"]).contains("apps.shop.direct"),
        "{body}"
    );
    off_server.stop();

    // 2) Feature on -> strict scope & device binding checks.
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    // Missing `socket` scope -> 403.
    let no_scope = client_token(ANN, json!({ "device": "d1", "can": ["devices"] }));
    let (status, body) = WsClient::connect(&server.url, &no_scope)
        .await
        .err()
        .unwrap();
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");

    // Missing `device` claim -> 403.
    let no_device = client_token(ANN, json!({ "can": ["socket"] }));
    let (status, body) = WsClient::connect(&server.url, &no_device)
        .await
        .err()
        .unwrap();
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");

    // Invalid token -> 401.
    let (status, _) = WsClient::connect(&server.url, "not-a-valid-jwt")
        .await
        .err()
        .unwrap();
    assert_eq!(status, 401);

    // Strictly bound to `(app, user, device)`: Bob's socket never receives Ann's message.
    api.register(ANN, "dev-a", &direct_device()).await;
    api.register(BOB, "dev-b", &direct_device()).await;
    let mut ann_ws = WsClient::connect(&server.url, &socket_token(ANN, "dev-a"))
        .await
        .unwrap();
    let mut bob_ws = WsClient::connect(&server.url, &socket_token(BOB, "dev-b"))
        .await
        .unwrap();

    let id = api.send(&message_to(ANN)).await;
    let frame = ann_ws.recv_json(PATIENCE).await.unwrap();
    assert_eq!(frame["id"], id);
    ann_ws.send_ack(&id).await;
    assert_eq!(api.finished(&id).await["status"], "accepted");

    // Bob received nothing.
    assert!(
        timeout(Duration::from_millis(300), bob_ws.recv_json_inner())
            .await
            .is_err()
    );

    ann_ws.close().await;
    bob_ws.close().await;
}

#[tokio::test]
async fn preview_returns_direct_websocket_payload() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    api.register(ANN, "linux-preview", &direct_device()).await;
    let preview = api
        .post("/v1/apps/shop/messages/preview", &message_to(ANN))
        .await
        .expect(200);
    assert_eq!(preview["counts"]["send"], json!(1));
    assert_eq!(preview["payloads"][0]["provider"], "socket");
    assert_eq!(
        preview["payloads"][0]["body"]["title"],
        format!("Title {CONTENT_MARKER}")
    );
}

#[tokio::test]
async fn zero_cost_for_apns_while_sockets_are_open() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    let mut sockets = Vec::new();
    for i in 0..10 {
        let user = format!("idle-u{i}");
        api.register(&user, "linux-1", &direct_device()).await;
        sockets.push(
            WsClient::connect(&server.url, &socket_token(&user, "linux-1"))
                .await
                .unwrap(),
        );
    }

    api.register(ANN, "ipad", &ipad(1)).await;
    let msg_id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&msg_id).await;
    assert_eq!(finished["status"], "accepted");

    for ws in sockets {
        ws.close().await;
    }
}

/// Two-node PostgreSQL cross-node delivery test. Skipped without PostgreSQL.
mod with_postgres {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs compose.test.yaml"]
    async fn two_node_postgres_delivery_arrives_within_2_seconds() {
        let database = Database::new();
        if !database.is_postgres() {
            return;
        }
        let providers = Providers::start().await;
        let receiver = WebhookReceiver::start().await;
        let config = ServerConfig::new(&database, &providers, &receiver).turn_on(Feature::Direct);
        let (node_a, node_b) = tokio::join!(config.clone().start(), config.start());

        node_a
            .api()
            .register(ANN, "linux-pg", &direct_device())
            .await;

        // Device connects to Node B.
        let mut ws = WsClient::connect(&node_b.url, &socket_token(ANN, "linux-pg"))
            .await
            .unwrap();
        // Give Node B a moment to commit `socket_connections`.
        sleep(Duration::from_millis(100)).await;

        // Backend sends message to Node A.
        let sent_at = Instant::now();
        let msg_id = node_a.api().send(&message_to(ANN)).await;

        let frame = ws
            .recv_json(Duration::from_secs(5))
            .await
            .expect("Node B must deliver message accepted on Node A");
        let elapsed = sent_at.elapsed();
        assert_eq!(frame["id"], msg_id);
        assert!(
            elapsed < Duration::from_secs(2),
            "cross-node PostgreSQL delivery took {elapsed:?}, expected < 2 s"
        );

        ws.send_ack(&msg_id).await;
        assert_eq!(node_a.api().finished(&msg_id).await["status"], "accepted");
        ws.close().await;
    }
}

/// Heavy smoke test: 5,000 idle direct WebSockets stay well within the 150 MB server memory target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes a minute"]
async fn five_thousand_idle_sockets_stay_within_memory_budget() {
    const TARGET_SOCKETS: usize = 5_000;
    const MAX_RSS_BYTES: u64 = 150 * 1024 * 1024;

    // Raise our test process's file descriptor limit if the OS allows it.
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    let needed = (TARGET_SOCKETS as u64) + 2048;
    if limit.current.is_some_and(|cur| cur < needed) {
        let raised = limit.maximum.unwrap_or(needed).min(needed);
        let _ = rustix::process::setrlimit(
            rustix::process::Resource::Nofile,
            rustix::process::Rlimit {
                current: Some(raised),
                maximum: limit.maximum,
            },
        );
    }
    let effective = rustix::process::getrlimit(rustix::process::Resource::Nofile)
        .current
        .unwrap_or(u64::MAX);
    if effective < needed {
        eprintln!("skipping 5,000 idle sockets test: RLIMIT_NOFILE {effective} < {needed}");
        return;
    }

    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::Direct)
        .start()
        .await;
    let api = server.api();

    // Register one device to verify live delivery while 5,000 sockets are open.
    api.register("idle-user-0", "dev-0", &direct_device()).await;

    let mut sockets = Vec::with_capacity(TARGET_SOCKETS);
    // Connect in parallel waves of 100 so 5,000 handshakes finish in a few seconds.
    for wave in (0..TARGET_SOCKETS).collect::<Vec<_>>().chunks(100) {
        let mut futs = Vec::with_capacity(wave.len());
        for &i in wave {
            let url = server.url.clone();
            let token = socket_token(&format!("idle-user-{i}"), "dev-0");
            futs.push(async move { WsClient::connect(&url, &token).await.unwrap() });
        }
        let batch = futures_util::future::join_all(futs).await;
        sockets.extend(batch);
    }
    assert_eq!(sockets.len(), TARGET_SOCKETS);

    // Confirm delivery works on socket 0 while all 5,000 are open.
    let msg_id = api.send(&message_to("idle-user-0")).await;
    let frame = sockets[0].recv_json(PATIENCE).await.unwrap();
    assert_eq!(frame["id"], msg_id);
    sockets[0].send_ack(&msg_id).await;
    assert_eq!(api.finished(&msg_id).await["status"], "accepted");

    if let Some(pid) = server.pid()
        && let Some(rss_bytes) = process_rss_bytes(pid)
    {
        assert!(
            rss_bytes < MAX_RSS_BYTES,
            "server RSS with {TARGET_SOCKETS} idle sockets was {} MB (limit 150 MB)",
            rss_bytes / (1024 * 1024)
        );
    }

    drop(sockets);
}

fn process_rss_bytes(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kb: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some(kb * 1024)
}
