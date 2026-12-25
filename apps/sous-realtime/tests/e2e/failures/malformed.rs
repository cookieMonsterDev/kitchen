//! Clients and backends send what makes no sense. It is the same in every run, see [`SEED`].

use std::collections::BTreeSet;

use futures_util::{SinkExt, StreamExt, future::join_all};
use reqwest::Url;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    join,
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    client_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use super::config;
use crate::support::{
    API_KEY, Client, Event, PATIENCE, Random, Reader, Server, StreamClient, publish_numbers,
    wait_until,
};

const SEED: u64 = 20_261_225;

/// Instead of a code, when the connection has ended without one.
const LOST: u16 = 0;

/// Clients at the same time.
const CLIENTS: u64 = 32;

const NAMESPACES: &str = "[default]
    subscribe = \"everyone\"
    publish = \"everyone\"
    read_history = \"everyone\"
    read_presence = \"everyone\"
    history_size = 10
    history_ttl = \"10m\"
    presence = true
    join_leave = \"requested\"
    [default.activity.typing]
    lifetime = \"10s\"";

type Codes = BTreeSet<u16>;

/// What takes the place of a part of a message.
const STRANGE: &[&[u8]] = &[
    b"",
    b"null",
    b"-1",
    b"0.5",
    b"1e999",
    b"18446744073709551616",
    b"[[[[[[[[",
    b"{}",
    b"\n",
    b"\0",
    b"\"\\ud800\"",
    b"\xc3\x28",
    b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01",
    b"\xff\xff\xff\xff\x0f",
];

/// Changes some places of a message.
fn damage(random: &mut Random, message: &mut Vec<u8>) {
    for _ in 0..=random.below(3) {
        let start = random.below(message.len() + 1);
        let end = start + random.below((message.len() - start).min(20) + 1);
        match random.below(6) {
            0 if start < message.len() => message[start] ^= 1 << random.below(8),
            1 => message.truncate(start),
            2 => {
                let part = message[start..end].to_vec();
                message.splice(start..start, part);
            }
            3 => {
                let count = random.below(20);
                message.splice(start..start, random.bytes(count));
            }
            4 => {
                message.drain(start..end);
            }
            _ => {
                message.splice(start..end, random.one_of(STRANGE).iter().copied());
            }
        }
    }
}

/// Commands that a client can send, with an ID for the reply.
fn commands(id: u64) -> Vec<Value> {
    let typing = json!({ "channel": "a", "kind": "typing" });
    vec![
        json!({ "id": id, "subscribe": { "channel": "a" } }),
        json!({ "id": id, "subscribe": {
            "channel": "b", "recover": true, "offset": 3, "epoch": "abcd", "flag": 1,
            "join_leave": true, "data": { "a": [1, "b", null] },
        } }),
        json!({ "id": id, "unsubscribe": { "channel": "a" } }),
        json!({ "id": id, "publish": { "channel": "a", "data": { "text": "\u{e9}\n" } } }),
        json!({ "id": id, "presence": { "channel": "a" } }),
        json!({ "id": id, "presence_stats": { "channel": "a" } }),
        json!({ "id": id, "history": {
            "channel": "a", "limit": 10, "reverse": true,
            "since": { "offset": 5, "epoch": "abcd" },
        } }),
        json!({ "id": id, "rpc": { "method": "activity:set", "data": typing } }),
        json!({ "id": id, "refresh": { "token": "a.b.c" } }),
        json!({ "id": id, "sub_refresh": { "channel": "a", "token": "a.b.c" } }),
        json!({ "id": id, "ping": {} }),
        json!({ "send": { "data": 1 } }),
        json!({}),
    ]
}

/// The bytes of a number in Protobuf.
fn varint(mut number: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while number > 127 {
        bytes.push(number as u8 | 128);
        number >>= 7;
    }
    bytes.push(number as u8);
    bytes
}

fn with_length(bytes: &[u8]) -> Vec<u8> {
    [&varint(bytes.len() as u64), bytes].concat()
}

/// The numbers and names of fields whose names in JSON are the same.
const REQUESTS: &[(u64, &str)] = &[
    (4, "connect"),
    (5, "subscribe"),
    (6, "unsubscribe"),
    (7, "publish"),
    (8, "presence"),
    (9, "presence_stats"),
    (10, "history"),
    (11, "ping"),
    (12, "send"),
    (13, "rpc"),
    (14, "refresh"),
    (15, "sub_refresh"),
];

/// The fields of requests, which have different numbers in some of them.
fn field_number(request: &str, name: &str) -> u64 {
    match (request, name) {
        (_, "channel") | ("refresh", "token") | ("since", "offset") => 1,
        ("history", "limit") => 7,
        ("history", "since") => 8,
        ("history", "reverse") => 9,
        ("subscribe", "recover") => 3,
        ("subscribe", "epoch") => 6,
        ("subscribe", "offset") => 7,
        ("subscribe", "data") => 8,
        ("subscribe", "join_leave") => 11,
        ("subscribe", "flag") => 14,
        ("rpc", "data") | ("send", "data") => 1,
        ("rpc", "method") | (_, "token" | "data" | "epoch") => 2,
        other => panic!("{other:?}"),
    }
}

/// Writes a request, or something in it, with Protobuf.
fn write_fields(name: &str, fields: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (field, value) in fields.as_object().unwrap() {
        let key = field_number(name, field) << 3;
        let number = value.as_u64().or(value.as_bool().map(u64::from));
        if let Some(number) = number.filter(|_| field != "data") {
            bytes.extend([varint(key), varint(number)].concat());
            continue;
        }
        let value = match value {
            Value::String(text) => text.clone().into_bytes(),
            fields if field == "since" => write_fields(field, fields),
            data => data.to_string().into_bytes(),
        };
        bytes.extend([varint(key | 2), with_length(&value)].concat());
    }
    bytes
}

/// How the bytes of a client look.
#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    Json,
    Protobuf,
}

impl Encoding {
    fn write(self, commands: &[Value]) -> Vec<u8> {
        match self {
            Self::Json => {
                let lines: Vec<_> = commands.iter().map(Value::to_string).collect();
                lines.join("\n").into_bytes()
            }
            Self::Protobuf => {
                let messages = commands.iter().map(|command| {
                    let mut bytes = match command["id"].as_u64() {
                        Some(id) => [varint(1 << 3), varint(id)].concat(),
                        None => Vec::new(),
                    };
                    for (number, name) in REQUESTS {
                        if command[name].is_object() {
                            let request = write_fields(name, &command[name]);
                            bytes.extend([varint(number << 3 | 2), with_length(&request)].concat());
                        }
                    }
                    with_length(&bytes)
                });
                messages.collect::<Vec<_>>().concat()
            }
        }
    }

    fn content_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Protobuf => "application/octet-stream",
        }
    }

    /// Up to three commands, and most of the time something is wrong with them.
    fn random_message(self, random: &mut Random) -> Vec<u8> {
        let count = 1 + random.below(3);
        let some = (0..count).map(|_| {
            let id = 2 + random.below(1000) as u64;
            random.one_of(&commands(id)).clone()
        });
        let mut message = self.write(&some.collect::<Vec<_>>());
        if random.below(5) > 0 {
            damage(random, &mut message);
        }
        message
    }
}

fn random_encoding(random: &mut Random) -> Encoding {
    *random.one_of(&[Encoding::Json, Encoding::Protobuf])
}

fn has(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}

/// Opens a connection that is reset at the end. Otherwise the system would keep its port for a while,
/// and there are too few of them for many tests.
async fn connect(address: &str) -> TcpStream {
    let stream = TcpStream::connect(address).await.unwrap();
    stream.set_zero_linger().unwrap();
    stream
}

/// The code with which the server ends a connection over which such messages come, or `None` when it
/// still answers.
async fn use_websocket(address: &str, random: &mut Random) -> Option<u16> {
    let encoding = random_encoding(random);
    let stream = connect(address).await;
    let url = format!("ws://{address}/connection/websocket");
    let mut request = url.into_client_request().unwrap();
    if encoding == Encoding::Protobuf {
        let protocol = "centrifuge-protobuf".parse().unwrap();
        let headers = request.headers_mut();
        headers.insert("sec-websocket-protocol", protocol);
    }
    let (mut socket, _) = client_async(request, stream).await.unwrap();
    let mut connect = encoding.write(&[json!({ "id": 1, "connect": {} })]);
    if random.below(5) == 0 {
        damage(random, &mut connect);
    }
    let mut messages = vec![connect];
    for _ in 0..random.below(8) {
        messages.push(encoding.random_message(random));
    }
    let last = u64::from(u32::MAX);
    let rpc = json!({ "method": "unknown" });
    messages.push(encoding.write(&[json!({ "id": last, "rpc": rpc })]));
    for message in messages {
        let is_text = encoding == Encoding::Json;
        let message = match String::from_utf8(message) {
            Ok(text) if is_text => Message::text(text),
            Ok(text) => Message::binary(text.into_bytes()),
            Err(error) => Message::binary(error.into_bytes()),
        };
        if socket.send(message).await.is_err() {
            break;
        }
    }
    let last_id = match encoding {
        Encoding::Json => last.to_string().into_bytes(),
        Encoding::Protobuf => varint(last),
    };
    let end = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(frame))) => return Some(frame.unwrap().code.into()),
                Some(Ok(message)) => {
                    if has(&message.into_data(), &last_id) {
                        return None;
                    }
                }
                // The code is lost when the server has not read everything.
                Some(Err(_)) | None => return Some(LOST),
            }
        }
    };
    let end = timeout(PATIENCE, end).await;
    end.expect("the server neither answers nor ends the connection")
}

/// Frames that are wrong themselves, on a connection that is open for WebSocket.
async fn use_broken_frames(address: &str, random: &mut Random) {
    let stream = connect(address).await;
    let url = format!("ws://{address}/connection/websocket");
    let (mut socket, _) = client_async(url, stream).await.unwrap();
    let connect = r#"{"id":1,"connect":{}}"#;
    socket.send(Message::text(connect)).await.unwrap();
    socket.next().await.unwrap().unwrap();
    let mut stream = socket.into_inner();
    let mask = random.bytes(4);
    let body = Encoding::Json.random_message(random);
    let masked = body.iter().zip(mask.iter().cycle());
    let masked = masked.map(|(byte, mask)| byte ^ mask).collect::<Vec<_>>();
    let len = body.len() as u16;
    let mut frame = [&[0x81, 0x80 | 126][..], &len.to_be_bytes(), &mask, &masked].concat();
    match random.below(4) {
        // A length that no memory has.
        0 => frame
            .splice(1..4, [&[0xff][..], &[0x7f; 8]].concat())
            .for_each(drop),
        1 => frame.insert(0, random.next() as u8),
        2 => frame = random.bytes(200),
        _ => damage(random, &mut frame),
    }
    let _ = stream.write_all(&frame).await;
    read_to_end(stream).await;
}

/// Requests that are wrong before anything of this server is in them.
async fn use_broken_http(address: &str, random: &mut Random) {
    const REQUESTS: &[&str] = &[
        "GET /connection/websocket HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        "POST /connection/http_stream HTTP/1.1\r\nHost: a\r\nContent-Length: 21\r\n\r\n\
         {\"id\":1,\"connect\":{}}",
        "POST /emulation HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n\
         2\r\n{}\r\n0\r\n\r\n",
        "GET /connection/sse?cf_connect=%7B%22id%22%3A1%7D HTTP/1.1\r\nHost: a\r\n\r\n",
    ];
    let mut stream = connect(address).await;
    let mut request = random.one_of(REQUESTS).as_bytes().to_vec();
    damage(random, &mut request);
    let _ = stream.write_all(&request).await;
    read_to_end(stream).await;
}

/// Sends nothing more, and waits until the server closes the connection too.
async fn read_to_end(mut stream: TcpStream) {
    let _ = stream.shutdown().await;
    let mut received = Vec::new();
    let end = timeout(PATIENCE, stream.read_to_end(&mut received)).await;
    let _ = end.expect("the server keeps a connection that the client has closed");
}

/// Connects without WebSocket, and returns the status.
async fn use_stream(http: &reqwest::Client, address: &str, random: &mut Random) -> u16 {
    let encoding = random_encoding(random);
    let mut body = encoding.write(&[json!({ "id": 1, "connect": {} })]);
    if random.below(2) == 0 {
        body.extend(encoding.random_message(random));
    } else {
        damage(random, &mut body);
    }
    let request = if random.below(2) == 0 {
        let url = format!("http://{address}/connection/sse");
        let text = String::from_utf8_lossy(&body);
        http.get(Url::parse_with_params(&url, [("cf_connect", text)]).unwrap())
    } else {
        let request = http.post(format!("http://{address}/connection/http_stream"));
        let request = request.header("Content-Type", encoding.content_type());
        request.body(body)
    };
    let mut response = request.send().await.unwrap();
    let status = response.status().as_u16();
    // A connection goes on until this is dropped.
    let chunk = timeout(PATIENCE, response.chunk()).await;
    let _ = chunk.expect("the server says something");
    status
}

/// Sends for a client that is connected, and returns the status.
async fn use_emulation(http: &reqwest::Client, client: &StreamClient, random: &mut Random) -> u16 {
    let command = random.one_of(&commands(2)).clone();
    let mut body = client.message(&command).into_bytes();
    damage(random, &mut body);
    let encoding = random_encoding(random);
    let request = http.post(client.url("/emulation"));
    let request = request.header("Content-Type", encoding.content_type());
    let response = request.body(body).send().await.unwrap();
    response.status().as_u16()
}

/// Calls the server API, and returns the status.
async fn use_api(http: &reqwest::Client, address: &str, random: &mut Random) -> u16 {
    let calls = [
        (
            "publish",
            json!({ "channel": "a", "data": 1, "tags": { "a": "b" }, "version": 3 }),
        ),
        (
            "publish",
            json!({ "channel": "a", "b64data": "YQ==", "idempotency_key": "a" }),
        ),
        ("broadcast", json!({ "channels": ["a", "b"], "data": [1] })),
        (
            "subscribe",
            json!({ "user": "ann", "channel": "a", "recover_since": { "offset": 1 } }),
        ),
        ("unsubscribe", json!({ "user": "ann", "channel": "a" })),
        (
            "disconnect",
            json!({ "user": "ann", "disconnect": { "code": 4000, "reason": "a" } }),
        ),
        ("refresh", json!({ "user": "ann", "expire_at": 1 })),
        ("presence", json!({ "channel": "a" })),
        ("presence_stats", json!({ "channel": "a" })),
        (
            "history",
            json!({ "channel": "a", "limit": -1, "since": { "offset": 1, "epoch": "" } }),
        ),
        ("history_remove", json!({ "channel": "a" })),
        ("channels", json!({ "pattern": "a*" })),
        ("info", json!({})),
        ("status", json!({ "ids": ["ann"] })),
        (
            "batch",
            json!({ "commands": [{ "publish": { "channel": "a", "data": 1 } }] }),
        ),
    ];
    let (method, call) = random.one_of(&calls);
    let mut body = call.to_string().into_bytes();
    damage(random, &mut body);
    let request = http.post(format!("http://{address}/api/{method}"));
    let request = request.header("X-API-Key", API_KEY).body(body);
    request.send().await.unwrap().status().as_u16()
}

/// What one of the clients does, again and again. Returns the codes with which its connections with
/// WebSocket have ended, and the statuses of other requests.
async fn misbehave(server: &Server, seed: u64, rounds: usize) -> (Codes, Codes) {
    let mut random = Random::new(seed);
    let http = reqwest::Client::new();
    let address = server.address();
    let mut client = StreamClient::connect(address, false).await;
    let (mut codes, mut statuses) = (Codes::new(), Codes::new());
    for _ in 0..rounds {
        for _ in 0..3 {
            codes.extend(use_websocket(address, &mut random).await);
        }
        use_broken_frames(address, &mut random).await;
        use_broken_http(address, &mut random).await;
        statuses.insert(use_stream(&http, address, &mut random).await);
        statuses.insert(use_emulation(&http, &client, &mut random).await);
        if random.below(10) == 0 {
            client = StreamClient::connect(address, false).await;
        }
        statuses.insert(use_api(&http, address, &mut random).await);
    }
    (codes, statuses)
}

async fn start() -> Server {
    let config = config()
        .on_one_node()
        .set("NAMESPACES", NAMESPACES)
        // The HTTP server does not see that a client has gone if there was something after the
        // request. The next ping ends the connection then.
        .set("PING_INTERVAL_SECONDS", 8)
        .set("PONG_TIMEOUT_SECONDS", 2);
    config.start().await
}

/// Some of the memory is given back only after a while, and some stays in any case, such as the
/// positions of channels.
async fn wait_until_memory_is_free(server: &Server, before: u64) {
    let is_free = async || server.memory() < before + 10_000_000;
    wait_until("the memory is free again", is_free).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_data_harms_only_the_connection_that_sends_it() {
    // Without failures nobody sees it.
    eprintln!("the seed is {SEED}");
    let server = start().await;
    let mut reader = Reader::start(&[&server], "witness").await;
    let misbehave_all = async |first: u64, rounds: usize| {
        let clients = (0..CLIENTS).map(|index| misbehave(&server, first + index, rounds));
        let (codes, statuses): (Vec<_>, Vec<_>) = join_all(clients).await.into_iter().unzip();
        let codes: Codes = codes.into_iter().flatten().collect();
        // 3005 and 4000 are what calls of the API ask for.
        let is_final = |code: &u16| matches!(code, &LOST | 3005 | 3500..4000 | 4000);
        assert!(codes.iter().all(is_final), "{codes:?}");
        assert!(codes.contains(&3501), "{codes:?}");
        let statuses: Codes = statuses.into_iter().flatten().collect();
        let expected = Codes::from([200, 204, 400, 404]);
        assert!(statuses.is_subset(&expected), "{statuses:?}");
    };
    // What is used once stays, such as buffers and threads.
    misbehave_all(SEED, 5).await;
    let before = server.memory();
    let publishers = [&server];
    let (published, ()) = join!(
        publish_numbers(&publishers, "witness", 1..=500),
        misbehave_all(SEED + CLIENTS, 25),
    );
    reader.read_until(500).await;
    reader.assert_has_everything(&published);
    assert_eq!(reader.count(&Event::Subscribed), 1);
    wait_until_memory_is_free(&server, before).await;

    let mut client = Client::connect(server.address()).await;
    client.subscribe("a").await;
    server.publish("a", 1).await;
    assert_eq!(client.publication().await.1, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_without_an_end_takes_no_memory() {
    const MAX_BYTES: usize = 64 * 1024 * 1024;
    let server = start().await;
    let chunk = |len: usize| {
        let line = format!("{len:x}\r\n");
        [line.as_bytes(), &vec![b'a'; len], b"\r\n"].concat()
    };
    // The header of a frame of 60,000 bytes with a mask of zeros, and whether others follow.
    let frame = |head: [u8; 2]| {
        let len = 60_000_u16.to_be_bytes();
        [&head[..], &len, &[0; 4], &[b' '; 60_000]].concat()
    };
    let upgrade = "GET /connection/websocket HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\n\
        Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
        Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    let post = |path: &str| {
        let head = format!("POST {path} HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n");
        head.into_bytes()
    };
    let endless = [
        // A message in many fragments, and one that says how large it will be.
        (
            [upgrade.as_bytes(), &frame([0x01, 0xfe])].concat(),
            frame([0x00, 0xfe]),
        ),
        (
            [upgrade.as_bytes(), &[0x81, 0xff, 0x7f], &[0xff; 7], &[0; 4]].concat(),
            vec![b' '; 60_000],
        ),
        (b"GET / HTTP/1.1\r\n".to_vec(), b"a: b\r\n".repeat(10_000)),
        (b"GET /".to_vec(), vec![b'a'; 60_000]),
        (post("/connection/http_stream"), chunk(60_000)),
        (post("/emulation"), chunk(60_000)),
        (post("/api/publish"), chunk(60_000)),
    ];
    let before = server.memory();
    let senders = endless.iter().map(async |(start, rest)| {
        let mut stream = connect(server.address()).await;
        let mut sent = start.len();
        if stream.write_all(start).await.is_err() {
            return;
        }
        while let Ok(Ok(())) = timeout(PATIENCE, stream.write_all(rest)).await {
            sent += rest.len();
            let start = String::from_utf8_lossy(&start[..start.len().min(40)]);
            assert!(sent < MAX_BYTES, "the server reads all of {start}");
        }
    });
    join_all(senders).await;
    wait_until_memory_is_free(&server, before).await;
    Client::connect(server.address()).await;
}
