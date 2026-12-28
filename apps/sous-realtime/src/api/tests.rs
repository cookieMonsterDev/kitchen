//! Sends requests to the router, as the front door does. The answers to those that Centrifugo takes
//! too are those of Centrifugo 6.10.6, except where a comment says otherwise.

use std::{borrow::Cow, cell::Cell, num::NonZeroUsize, pin::pin, time::Duration};

use axum::body::{Body, to_bytes};
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use serde_json::{Value, json};
use tokio::task::yield_now;

use super::*;
use crate::{
    access::{Extension, Grant, Overrides},
    codes::Disconnect,
    config,
    frame::Wire,
    node::{
        Control, Inbox, Order, PublishOptions, ShardMessage, Target,
        testing::{message, node},
    },
    protocol::StreamPosition,
};

const NAMESPACES: &str = "
    [default]
    [chat]
    [chat.activity.dance]
    [with_history]
    history_size = 10
    history_ttl = '1m'
    [with_presence]
    presence = true
    [binary]
    data_format = 'binary'
    [binary_history]
    data_format = 'binary'
    history_size = 10
    history_ttl = '1m'
";

const MAX_BODY_BYTES: usize = 1_000_000;

/// A node with one shard, on which nobody works.
struct Server {
    api: Api,
    node: Arc<Node>,
    inbox: Inbox,
}

impl Server {
    /// A server with the key `secret`, and what limits the key from TOML.
    fn new(permissions: &str) -> Self {
        let (mut node, mut inboxes) = node(NAMESPACES, 1);
        let limits = &mut Arc::get_mut(&mut node).unwrap().config.limits;
        limits.api_request_bytes = NonZeroUsize::new(MAX_BODY_BYTES).unwrap();
        let hash = hex::encode(Sha256::digest("secret"));
        let toml = format!("[web]\nsecret_sha256 = '{hash}'\n{permissions}");
        let keys = config::api_keys(&toml, &node.config.namespaces).unwrap();
        Self {
            api: Api::new(Arc::clone(&node), keys, &Telemetry::default()),
            node,
            inbox: inboxes.remove(0),
        }
    }

    async fn send(&self, mut request: Request<Body>) -> (u16, String) {
        self.api.authorize(&mut request);
        let router = TowerToHyperService::new(self.api.router.clone());
        let response = router.call(request).await.unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.into()).unwrap())
    }

    /// Calls a method with a valid key.
    async fn post(&self, method: &str, body: impl Into<Body>) -> (u16, String) {
        self.send(request(method, ("x-api-key", "secret"), body))
            .await
    }

    /// Returns the answer to a request that is well-formed.
    async fn call(&self, method: &str, body: Value) -> Value {
        let (status, answer) = self.post(method, body.to_string()).await;
        assert_eq!(status, 200, "{method} {body}: {answer}");
        serde_json::from_str(&answer).unwrap()
    }

    /// Calls a method while the shard takes what arrives, without which an order gets no answer. Also
    /// returns for each of these messages the order, if it is one.
    async fn call_on_shard(&mut self, method: &str, body: Value) -> (Value, Vec<Option<Control>>) {
        let unused = node("", 1).1.remove(0);
        let mut inbox = std::mem::replace(&mut self.inbox, unused);
        let mut messages = Vec::new();
        let mut taken = Vec::new();
        let order = |message| match message {
            ShardMessage::Control(control, _taken) => Some(Control::clone(&control)),
            _ => None,
        };
        let take = async {
            loop {
                inbox.receive(&mut messages, 1).await;
                taken.extend(messages.drain(..).map(order));
            }
        };
        let answer = tokio::select! {
            answer = self.call(method, body) => answer,
            () = take => unreachable!("the shard goes on"),
        };
        inbox.try_receive(&mut messages, usize::MAX);
        taken.extend(messages.drain(..).map(order));
        self.inbox = inbox;
        (answer, taken)
    }

    /// Publishes so much that later publications wait.
    async fn congest(&self) {
        let namespace = self.node.namespace("a").unwrap();
        self.node.join("a", 0);
        while !self.node.is_congested() {
            let data = message(vec![b'1'; 1024 * 1024]);
            let options = PublishOptions::default();
            let data = Cow::Owned(data);
            let result = self.node.publish("a", namespace, data, &options);
            result.await.unwrap();
        }
    }

    fn received(&mut self) -> Vec<ShardMessage> {
        let mut messages = Vec::new();
        self.inbox.try_receive(&mut messages, usize::MAX);
        messages
    }

    /// The publications that arrived at the shard, as clients with JSON see them.
    fn publications(&mut self) -> Vec<Value> {
        let json = |message| match message {
            ShardMessage::Broadcast(broadcast) => {
                let frame = broadcast.frame(Wire::HttpStreamJson).unwrap();
                let text = String::from_utf8_lossy(frame.as_bytes());
                let reply: Value = serde_json::from_str(&text).unwrap();
                reply["push"].clone()
            }
            _ => panic!("not a publication"),
        };
        self.received().into_iter().map(json).collect()
    }

    fn orders(&mut self) -> Vec<Control> {
        let order = |message| match message {
            ShardMessage::Control(control, _taken) => Control::clone(&control),
            _ => panic!("not an order"),
        };
        self.received().into_iter().map(order).collect()
    }
}

/// A request to a method, with one header.
fn request(method: &str, header: (&str, &str), body: impl Into<Body>) -> Request<Body> {
    Request::post(format!("/api/{method}"))
        .header(header.0, header.1)
        .body(body.into())
        .unwrap()
}

fn error(code: u32, message: &str) -> Value {
    json!({"error": {"code": code, "message": message}})
}

fn bad_request() -> Value {
    error(107, "bad request")
}

fn unknown_channel() -> Value {
    error(102, "unknown channel")
}

fn not_available() -> Value {
    error(108, "not available")
}

fn denied() -> Value {
    error(103, "permission denied")
}

#[tokio::test]
async fn publishes_what_the_backend_sends() {
    let mut server = Server::new("");
    for channel in ["chat:1", "binary:1", "with_history:1"] {
        server.node.join(channel, 0);
    }
    for (body, publication) in [
        (
            r#"{"channel": "chat:1", "data": {"text": "hello"}}"#,
            json!({"data": {"text": "hello"}}),
        ),
        (
            r#"{"Channel":"chat:1","DATA":[1],"TAGS":{"Key":"v"},"new":[{}]}"#,
            json!({"data": [1], "tags": {"Key": "v"}}),
        ),
        (r#"{"channel":"chat:1","data":null}"#, json!({"data": null})),
        (
            r#"{"channel":"chat:\u0031","data":""}"#,
            json!({"data": ""}),
        ),
        (
            r#"{"channel":"chat:1","b64data":"","data":1,"tags":null,"skip_history":null}"#,
            json!({"data": 1}),
        ),
        (
            r#"{"channel":"chat:1","b64data":"e30=","data":1}"#,
            json!({"data": {}}),
        ),
        (
            r#"{"channel":"chat:1","data":1,"delta":true,"skip_history":true}"#,
            json!({"data": 1}),
        ),
    ] {
        let answer = server.post("publish", body).await;
        assert_eq!(answer, (200, r#"{"result":{}}"#.to_owned()), "{body}");
        let expected = json!({"channel": "chat:1", "pub": publication});
        assert_eq!(server.publications(), [expected], "{body}");
    }

    // Nothing that is not JSON goes to other namespaces.
    let body = json!({"channel": "binary:1", "b64data": "eA=="});
    assert_eq!(server.call("publish", body).await, json!({"result": {}}));
    let body = json!({"channel": "binary:1"});
    assert_eq!(server.call("publish", body).await, json!({"result": {}}));
    assert_eq!(server.received().len(), 2);
}

#[tokio::test]
async fn refuses_a_publication_with_the_code_of_centrifugo() {
    let mut server = Server::new("");
    server.node.join("chat:1", 0);
    let too_long = "a".repeat(256);
    for (body, expected) in [
        (json!({}), bad_request()),
        (json!({"data": {}}), bad_request()),
        (json!({"channel": "", "data": {}}), bad_request()),
        (json!({"channel": null, "data": {}}), bad_request()),
        (json!({"channel": "chat:1"}), bad_request()),
        (json!({"channel": "chat:1", "b64data": "?"}), bad_request()),
        (json!({"channel": "chat:1", "b64data": "eA"}), bad_request()),
        (
            json!({"channel": "chat:1", "b64data": "eA=="}),
            bad_request(),
        ),
        (
            json!({"channel": "unknown:chat", "data": 1}),
            unknown_channel(),
        ),
        (json!({"channel": "unknown:chat"}), unknown_channel()),
        // Centrifugo has no limit of its own here.
        (json!({"channel": too_long, "data": 1}), bad_request()),
        (Value::Null, bad_request()),
    ] {
        assert_eq!(
            server.call("publish", body.clone()).await,
            expected,
            "{body}"
        );
    }
    assert!(server.received().is_empty());
}

#[tokio::test]
async fn refuses_what_is_not_the_json_of_a_request() {
    let mut server = Server::new("");
    server.node.join("a", 0);
    for body in [
        &b""[..],
        b"{",
        b"[]",
        b"\"x\"",
        br#"{"channel":1,"data":{}}"#,
        br#"{"channel":"a","data":{}} x"#,
        br#"{"channel":"a","data":{}}{}"#,
        br#"{"channel":"a","data":{"a":}}"#,
        br#"{"channel":"a","data":1,"tags":{"a":1}}"#,
        br#"{"channel":"a","data":1,"version":-1}"#,
        br#"{"channel":"a","data":1,"version":"hunter2"}"#,
        br#"{"channel":"a","data":1,"skip_history":"x"}"#,
        b"{\"channel\":\"a\",\"data\":\"\xff\"}",
    ] {
        let (status, reason) = server.post("publish", body).await;
        assert_eq!(status, 400, "{}", body.escape_ascii());
        assert!(reason.contains("line 1, column"), "{reason}");
        assert!(!reason.contains("hunter2"), "{reason}");
    }
    assert_eq!(server.post("batch", "{").await.0, 400);
    let body = r#"{"commands":[{"publish":{"channel":"a","data":1}},{"publish":1}]}"#;
    let reason = "the method does not take this value, or not as many: line 1, column 62";
    assert_eq!(server.post("batch", body).await, (400, reason.to_owned()));
    assert_eq!(server.post("nope", "{}").await.0, 404);
    assert_eq!(server.post("Publish", "{}").await.0, 404);
    assert!(server.received().is_empty());

    let get = Request::get("/api/publish").header("x-api-key", "secret");
    let get = get.body(Body::empty()).unwrap();
    assert_eq!(server.send(get).await.0, 405);
}

#[tokio::test]
async fn refuses_a_body_that_is_too_large() {
    let server = Server::new("");
    let envelope = r#"{"channel":"a","data":""}"#.len();
    let body = |len: usize| {
        let text = "x".repeat(len - envelope);
        format!(r#"{{"channel":"a","data":"{text}"}}"#)
    };
    assert_eq!(server.post("publish", body(MAX_BODY_BYTES)).await.0, 200);
    for method in ["publish", "batch"] {
        let (status, answer) = server.post(method, body(MAX_BODY_BYTES + 1)).await;
        assert_eq!(status, 413);
        assert!(!answer.contains("xx"), "{answer}");
    }
}

#[tokio::test]
async fn needs_a_valid_key() {
    let mut server = Server::new("");
    server.node.join("a", 0);
    let body = r#"{"channel":"a","data":1}"#;
    for (header, status) in [
        (("x-api-key", "secret"), 200),
        (("authorization", "apikey secret"), 200),
        (("authorization", "ApiKey secret"), 200),
        (("x-api-key", "other"), 401),
        (("x-api-key", ""), 401),
        (("authorization", "secret"), 401),
        (("authorization", "bearer secret"), 401),
        (("accept", "*/*"), 401),
    ] {
        let (found, answer) = server.send(request("publish", header, body)).await;
        assert_eq!(found, status, "{header:?}");
        let is_refused = answer == "the API key is missing or unknown";
        assert_eq!(is_refused, status == 401, "{header:?}");
        assert_eq!(server.received().len(), usize::from(status == 200));
    }
    let batch = request("batch", ("x-api-key", "other"), "{}");
    assert_eq!(server.send(batch).await.0, 401);
}

#[tokio::test]
async fn an_error_can_set_the_status() {
    let server = Server::new("methods = ['publish', 'presence']");
    let transport = |method: &str, body: &'static str| {
        let mut request = request(method, ("x-api-key", "secret"), body);
        let mode = "transport".parse().unwrap();
        request
            .headers_mut()
            .insert("x-centrifugo-error-mode", mode);
        request
    };
    for (method, body, status, answer) in [
        (
            "publish",
            r#"{"channel":"a","data":1}"#,
            200,
            r#"{"result":{}}"#,
        ),
        (
            "publish",
            "{}",
            400,
            r#"{"code":107,"message":"bad request"}"#,
        ),
        (
            "publish",
            r#"{"channel":"unknown:a","data":1}"#,
            404,
            r#"{"code":102,"message":"unknown channel"}"#,
        ),
        (
            "presence",
            r#"{"channel":"a"}"#,
            400,
            r#"{"code":108,"message":"not available"}"#,
        ),
        (
            "info",
            "{}",
            403,
            r#"{"code":103,"message":"permission denied"}"#,
        ),
        (
            "batch",
            r#"{"commands":[{"publish":{}}]}"#,
            200,
            r#"{"replies":[{"error":{"code":107,"message":"bad request"}}]}"#,
        ),
    ] {
        let found = server.send(transport(method, body)).await;
        assert_eq!(found, (status, answer.to_owned()), "{method} {body}");
    }
    for (error, status) in [
        (ClientError::INTERNAL, 500),
        (ClientError::METHOD_NOT_FOUND, 404),
        (ClientError::TOO_MANY_REQUESTS, 429),
        (ClientError::UNRECOVERABLE_POSITION, 416),
    ] {
        assert_eq!(status_of(&error), status);
    }
}

#[tokio::test]
async fn broadcasts_to_every_channel_that_takes_it() {
    let mut server = Server::new("");
    for channel in ["chat:1", "chat:2", "binary:1"] {
        server.node.join(channel, 0);
    }
    let body = json!({"channels": ["chat:1", "x:1", "", "chat:2"], "data": {"text": "hello"}});
    let responses = json!([{"result": {}}, unknown_channel(), bad_request(), {"result": {}}]);
    let expected = json!({"result": {"responses": responses}});
    assert_eq!(server.call("broadcast", body).await, expected);
    let publication = json!({"data": {"text": "hello"}});
    let expected = ["chat:1", "chat:2"].map(|name| json!({"channel": name, "pub": publication}));
    assert_eq!(server.publications(), expected);

    let body = json!({"channels": ["chat:1", "binary:1"], "b64data": "eA=="});
    let expected = json!({"result": {"responses": [bad_request(), {"result": {}}]}});
    assert_eq!(server.call("broadcast", body).await, expected);
    assert_eq!(server.received().len(), 1);

    // A tag and a key that all of them get.
    let names = Vec::from_iter((0..20).map(|number| format!("chat:{}", number % 10)));
    for name in &names {
        server.node.join(name, 0);
    }
    let body = json!({"channels": names, "data": 1, "tags": {"a": "b"}, "idempotency_key": "k"});
    server.call("broadcast", body).await;
    let publication = json!({"data": 1, "tags": {"a": "b"}});
    let expected = names[..10].iter();
    let expected = expected.map(|name| json!({"channel": name, "pub": publication}));
    assert_eq!(server.publications(), Vec::from_iter(expected));

    for body in [
        json!({"data": {}}),
        json!({"channels": [], "data": {}}),
        json!({"channels": null, "data": {}}),
        json!({"channels": ["chat:1"], "b64data": "?"}),
    ] {
        assert_eq!(server.call("broadcast", body).await, bad_request());
    }
}

#[tokio::test]
async fn a_request_has_a_limited_number_of_commands_and_channels() {
    let server = Server::new("");
    let commands = |count: usize| json!({ "commands": vec![json!({}); count] }).to_string();
    assert_eq!(server.post("batch", commands(10_000)).await.0, 200);
    assert_eq!(server.post("batch", commands(10_001)).await.0, 400);
    let ids = |count: usize| json!({ "ids": vec!["a"; count] }).to_string();
    assert_eq!(server.post("status", ids(10_000)).await.0, 200);
    assert_eq!(server.post("status", ids(10_001)).await.0, 400);

    let publication = |count: usize| json!({ "channels": vec!["?:"; count], "data": 1 });
    let request = publication(100_001).to_string();
    assert_eq!(server.post("broadcast", request).await.0, 400);
    for (count, status) in [(50_000, 200), (50_001, 400)] {
        let commands = [50_000, count].map(|count| json!({ "broadcast": publication(count) }));
        let request = json!({ "commands": commands }).to_string();
        assert_eq!(server.post("batch", request).await.0, status, "{count}");
    }
}

/// Not even with many calls that ask for the same large history.
#[tokio::test]
async fn the_answers_to_a_batch_have_a_limited_size() {
    let server = Server::new("");
    let publication = json!({"channel": "with_history:1", "data": "a".repeat(MAX_BODY_BYTES / 4)});
    server.call("publish", publication).await;
    let history = json!({"history": {"channel": "with_history:1", "limit": -1}});
    for parallel in [false, true] {
        let commands = vec![&history; 10];
        let body = json!({"parallel": parallel, "commands": commands});
        let answer = server.call("batch", body).await;
        let replies = answer["replies"].as_array().unwrap();
        for (index, reply) in replies.iter().enumerate() {
            let is_answered = reply["history"]["publications"].is_array();
            // The fourth one exceeds the limit, but was made.
            assert_eq!(is_answered, index < 4, "{index}");
            assert!(is_answered || *reply == error(106, "limit exceeded"));
        }
    }
}

/// The backend would otherwise repeat a call that has already done something.
#[tokio::test]
async fn a_call_that_was_made_is_never_reported_as_failed() {
    let mut server = Server::new("");
    server.node.join("b", 0);
    let channels = vec!["a"; 99_000];
    let broadcast = json!({"broadcast": {"channels": channels, "data": 1}});
    let publish = json!({"publish": {"channel": "b", "data": 2}});
    let body = json!({"commands": [publish, broadcast, publish]});
    let answer = server.call("batch", body).await;
    let results = &answer["replies"][1]["broadcast"]["responses"];
    assert!(results.to_string().len() > MAX_BODY_BYTES);
    assert_eq!(answer["replies"][2], error(106, "limit exceeded"));
    assert_eq!(server.publications().len(), 1);
}

#[tokio::test]
async fn a_publication_waits_while_the_node_is_congested() {
    let mut server = Server::new("");
    for (command, reply) in [
        (
            json!({"publish": {"channel": "a", "data": 1}}),
            json!({"publish": {}}),
        ),
        (
            json!({"broadcast": {"channels": ["a"], "data": 1}}),
            json!({"broadcast": {"responses": [{"result": {}}]}}),
        ),
    ] {
        server.congest().await;
        let waiting = server.received().len();
        {
            let mut call = pin!(server.call("batch", json!({"commands": [command]})));
            let short = Duration::from_millis(20);
            assert!(tokio::time::timeout(short, &mut call).await.is_err());
            server.node.relieve();
            assert_eq!(call.await, json!({"replies": [reply]}));
        }
        assert!(waiting > 0);
        assert_eq!(server.received().len(), 1);
    }
}

#[tokio::test]
async fn few_calls_are_made_at_once_and_answered_in_order() {
    const COUNT: usize = 50;
    for at_once in [1, MAX_AT_ONCE] {
        let in_progress = Cell::new(0);
        let most = Cell::new(0);
        let calls = (0..COUNT).map(async |index| {
            in_progress.set(in_progress.get() + 1);
            most.set(most.get().max(in_progress.get()));
            // Of those that begin together, the last one is done first.
            for _ in index..COUNT {
                yield_now().await;
            }
            in_progress.set(in_progress.get() - 1);
            index
        });
        let results = run_calls(calls, at_once).await;
        assert_eq!(results, Vec::from_iter(0..COUNT));
        assert_eq!(most.get(), at_once);
    }
}

#[tokio::test]
async fn a_call_of_a_batch_waits_for_those_before_it_unless_they_are_parallel_and_few() {
    let mut server = Server::new("");
    server.congest().await;
    server.received();
    for (parallel, waiting, is_made) in [
        (false, 1, false),
        (true, MAX_AT_ONCE - 1, true),
        (true, MAX_AT_ONCE, false),
    ] {
        let mut commands = vec![json!({"publish": {"channel": "a", "data": 1}}); waiting];
        commands.push(json!({"disconnect": {"user": "42"}}));
        let call = server.call("batch", json!({"parallel": parallel, "commands": commands}));
        let short = Duration::from_millis(20);
        assert!(tokio::time::timeout(short, call).await.is_err());
        let orders = server.orders().len();
        assert_eq!(orders, usize::from(is_made), "{parallel} {waiting}");
    }
}

#[tokio::test]
async fn controls_the_connections_of_a_user() {
    let mut server = Server::new("");
    let user = || Target {
        user: "42".to_owned(),
        ..Target::default()
    };
    let subscribe = |grant, since| Order::Subscribe {
        channel: "chat:1".to_owned(),
        grant,
        since,
    };
    let forced = || Order::Disconnect {
        reason: Disconnect::FORCED,
        except: vec![],
    };
    let expired = || Order::Disconnect {
        reason: Disconnect::EXPIRED,
        except: vec![],
    };
    let one = Target {
        client: Some("c".to_owned()),
        session: Some("s".to_owned()),
        ..user()
    };
    let grant = Grant {
        info: Bytes::from(r#"{"name":"Ann"}"#),
        data: Bytes::from_static(b"x"),
        expire_at: Some(4_000_000_000),
        ids: None,
        overrides: Overrides {
            presence: Some(true),
            join_leave: Some(false),
            force_recovery: Some(true),
            activity: Some(true),
            ..Overrides::default()
        },
    };
    let since = StreamPosition {
        offset: 7,
        epoch: "e".to_owned(),
    };
    for (method, body, target, order) in [
        (
            "subscribe",
            json!({"user": "42", "channel": "chat:1"}),
            user(),
            subscribe(Grant::default(), None),
        ),
        (
            "subscribe",
            json!({
                "User": "42", "client": "c", "session": "s", "channel": "chat:1",
                "info": {"name": "Ann"}, "b64data": "eA==", "expire_at": 4_000_000_000_u32,
                "Recover_Since": {"Offset": 7, "epoch": "e"},
                "Override": {
                    "presence": {"value": true}, "Join_Leave": {"Value": false},
                    "force_positioning": null, "activity": {"value": true},
                },
            }),
            one.clone(),
            subscribe(grant, Some(since)),
        ),
        (
            "unsubscribe",
            json!({"user": "42", "client": "", "session": null, "channel": "chat:1"}),
            user(),
            Order::Unsubscribe {
                channel: "chat:1".to_owned(),
            },
        ),
        ("disconnect", json!({"user": "42"}), user(), forced()),
        ("disconnect", json!({}), Target::default(), forced()),
        (
            "disconnect",
            json!({
                "user": "42", "client": "c", "session": "s", "whitelist": ["a", "b"],
                "disconnect": {"code": 4001, "reason": "bye"},
            }),
            one,
            Order::Disconnect {
                reason: Disconnect {
                    code: 4001,
                    reason: "bye".into(),
                },
                except: vec!["a".to_owned(), "b".to_owned()],
            },
        ),
        (
            "refresh",
            json!({"user": "42", "info": {"a": 1}}),
            user(),
            Order::Refresh(Extension::default()),
        ),
        (
            "refresh",
            json!({"user": "42", "expire_at": 4_000_000_000_u32, "info": {"a": 1}}),
            user(),
            Order::Refresh(Extension {
                expire_at: Some(4_000_000_000),
                info: Some(Bytes::from(r#"{"a":1}"#)),
                ..Extension::default()
            }),
        ),
        (
            "refresh",
            json!({"user": "42", "expired": true, "expire_at": 4_000_000_000_u32}),
            user(),
            expired(),
        ),
        (
            "refresh",
            json!({"user": "42", "expire_at": 1}),
            user(),
            expired(),
        ),
        // Without an effect, as every user is meant only when there is none.
        (
            "disconnect",
            json!({"user": "42", "all_users": true, "label_filter": null}),
            user(),
            forced(),
        ),
    ] {
        let (answer, taken) = server.call_on_shard(method, body.clone()).await;
        assert_eq!(answer, json!({"result": {}}), "{method} {body}");
        assert_eq!(taken, [Some(Control { target, order })], "{method} {body}");
    }
}

#[tokio::test]
async fn refuses_orders_that_cannot_be_followed() {
    let mut server = Server::new("");
    for (method, body, expected) in [
        ("subscribe", json!({"user": "42"}), bad_request()),
        ("subscribe", json!({"channel": "x:1"}), unknown_channel()),
        (
            "subscribe",
            json!({"channel": "a", "expire_at": 1}),
            bad_request(),
        ),
        (
            "subscribe",
            json!({"channel": "a", "b64info": "?"}),
            bad_request(),
        ),
        (
            "subscribe",
            json!({"channel": "a", "b64data": "?"}),
            bad_request(),
        ),
        ("unsubscribe", json!({"user": "42"}), bad_request()),
        ("unsubscribe", json!({"channel": "x:1"}), unknown_channel()),
        // Centrifugo closes the connection with an invalid code.
        ("disconnect", json!({"disconnect": {}}), bad_request()),
        (
            "disconnect",
            json!({"disconnect": {"code": 2999}}),
            bad_request(),
        ),
        (
            "disconnect",
            json!({"disconnect": {"code": 5000}}),
            bad_request(),
        ),
        (
            "disconnect",
            json!({"disconnect": {"code": 69_536}}),
            bad_request(),
        ),
    ] {
        assert_eq!(
            server.call(method, body.clone()).await,
            expected,
            "{method} {body}"
        );
    }
    // Centrifugo without PRO ignores these, and then reaches other connections.
    for method in ["subscribe", "unsubscribe", "disconnect", "refresh"] {
        for body in [
            json!({"channel": "a", "all_users": true}),
            json!({"channel": "a", "user": "42", "label_filter": {"key": "a"}}),
        ] {
            assert_eq!(server.call(method, body).await, not_available(), "{method}");
        }
    }
    assert!(server.orders().is_empty());
}

#[tokio::test]
async fn tells_who_is_present() {
    let server = Server::new("");
    for (method, empty) in [
        ("presence", json!({"presence": {}})),
        ("presence_stats", json!({"num_clients": 0, "num_users": 0})),
    ] {
        for (body, expected) in [
            (
                json!({"channel": "with_presence:1"}),
                json!({"result": empty}),
            ),
            (json!({"channel": "chat:1"}), not_available()),
            (json!({"channel": "x:1"}), unknown_channel()),
            (json!({}), bad_request()),
        ] {
            assert_eq!(
                server.call(method, body.clone()).await,
                expected,
                "{method} {body}"
            );
        }
    }
}

#[tokio::test]
async fn history_needs_a_namespace_that_has_one() {
    let server = Server::new("");
    for method in ["history", "history_remove"] {
        for (body, expected) in [
            (json!({"channel": "chat:1", "limit": 2}), not_available()),
            (json!({"channel": "x:1"}), unknown_channel()),
            (json!({}), bad_request()),
        ] {
            assert_eq!(
                server.call(method, body.clone()).await,
                expected,
                "{method} {body}"
            );
        }
    }
    let body = json!({"channel": "with_history:1"});
    let answer = server.call("history_remove", body).await;
    assert_eq!(answer, json!({"result": {}}));
}

/// Centrifugo answers a whole batch with the status 500 then.
#[tokio::test]
async fn a_history_that_is_not_json_fails_only_its_own_call() {
    let server = Server::new("");
    for (channel, data) in [("binary_history:1", "eA=="), ("binary_history:2", "MQ==")] {
        let body = json!({"channel": channel, "b64data": data});
        assert!(server.call("publish", body).await["result"].is_object());
    }
    let history = |channel: &str| json!({"channel": channel, "limit": -1});
    let unreadable = history("binary_history:1");
    let answer = server.call("history", unreadable.clone()).await;
    assert_eq!(answer, not_available());

    let mut request = request("history", ("x-api-key", "secret"), unreadable.to_string());
    let mode = "transport".parse().unwrap();
    let headers = request.headers_mut();
    headers.insert("x-centrifugo-error-mode", mode);
    let expected = r#"{"code":108,"message":"not available"}"#;
    assert_eq!(server.send(request).await, (400, expected.to_owned()));

    let commands = [unreadable, history("binary_history:2")].map(|one| json!({"history": one}));
    let answer = server.call("batch", json!({"commands": commands})).await;
    assert_eq!(answer["replies"][0], not_available());
    let publications = &answer["replies"][1]["history"]["publications"];
    assert_eq!(*publications, json!([{"data": 1, "offset": 1}]));
}

#[tokio::test]
async fn an_answer_says_that_it_is_json() {
    let server = Server::new("");
    for body in ["{}", r#"{"channel":"chat:1","data":1}"#] {
        let mut request = request("publish", ("x-api-key", "secret"), body);
        server.api.authorize(&mut request);
        let router = TowerToHyperService::new(server.api.router.clone());
        let response = router.call(request).await.unwrap();
        let types = response.headers().get_all(CONTENT_TYPE);
        assert!(types.iter().eq(["application/json"]), "{body}");
    }
}

/// Answers the question of a node for its channels.
async fn list_channels(inbox: &mut Inbox, channels: &[(&str, u32)]) {
    let mut messages = Vec::new();
    inbox.receive(&mut messages, 1).await;
    let Some(ShardMessage::ListChannels(pattern, answers)) = messages.pop() else {
        panic!("not a question for channels");
    };
    for (channel, clients) in channels {
        if pattern.fits(channel) {
            answers.send(((*channel).to_owned(), *clients)).unwrap();
        }
    }
}

#[tokio::test]
async fn lists_the_channels_that_the_pattern_and_the_key_allow() {
    let channels = [
        ("news", 1),
        ("chat:1", 2),
        ("chat:22", 3),
        ("binary:1", 4),
        ("activity:chat:1", 5),
        ("status", 6),
    ];
    let count = |clients: u32| json!({"num_clients": clients});
    let all = json!({
        "news": count(1), "chat:1": count(2), "chat:22": count(3), "binary:1": count(4),
        "activity:chat:1": count(5), "status": count(6),
    });
    let chat = json!({"chat:1": count(2), "chat:22": count(3)});
    let with_feed = json!({"chat:1": count(2), "chat:22": count(3), "activity:chat:1": count(5)});
    for (limits, body, expected) in [
        ("", json!({}), all.clone()),
        ("", json!({"pattern": ""}), all),
        ("", json!({"Pattern": "chat:*"}), chat.clone()),
        ("", json!({"pattern": "nobody:*"}), json!({})),
        ("namespaces = ['chat']", json!({}), with_feed),
        (
            "namespaces = ['chat']",
            json!({"pattern": "chat:1"}),
            json!({"chat:1": count(2)}),
        ),
        (
            "namespaces = ['default']",
            json!({}),
            json!({"news": count(1)}),
        ),
    ] {
        let mut server = Server::new(limits);
        let mut inbox = std::mem::replace(&mut server.inbox, node("", 1).1.remove(0));
        let call = server.call("channels", body.clone());
        let (answer, ()) = tokio::join!(call, list_channels(&mut inbox, &channels));
        assert_eq!(
            answer,
            json!({"result": {"channels": expected}}),
            "{limits} {body}"
        );
    }
    let invalid = json!({"pattern": "{a"});
    assert_eq!(
        Server::new("").call("channels", invalid).await,
        bad_request()
    );
}

#[tokio::test]
async fn describes_the_node() {
    let server = Server::new("");
    server.node.place(0);
    let mut answer = server.call("info", json!({})).await;
    let node = &mut answer["result"]["nodes"][0];
    assert_eq!(node["uid"].take().as_str().unwrap().len(), 36);
    let expected = json!({
        "uid": null, "name": "node", "version": env!("CARGO_PKG_VERSION"),
        "num_clients": 1, "num_users": 0, "num_subs": 0, "num_channels": 0, "uptime": 0,
    });
    assert_eq!(*node, expected);
}

#[tokio::test]
async fn answers_the_commands_of_a_batch_in_order() {
    let mut server = Server::new("");
    server.node.join("test1", 0);
    server.node.join("test2", 0);
    for parallel in [false, true] {
        let body = json!({"parallel": parallel, "commands": [
            {"publish": {"channel": "test1", "data": {}}},
            {"publish": {"channel": "x:test2", "data": {}}},
            {"Broadcast": {"channels": ["test2", "x:1"], "data": 1}, "publish": null},
            {"presence_stats": {"channel": "with_presence:1"}},
            {"history_remove": {"channel": "with_history:1"}},
            {"history": {"channel": "test1"}},
            {"nope": {}},
            {"publish": null},
            {},
            {"batch": {"commands": []}},
        ]});
        let expected = json!({"replies": [
            {"publish": {}},
            unknown_channel(),
            {"broadcast": {"responses": [{"result": {}}, unknown_channel()]}},
            {"presence_stats": {"num_clients": 0, "num_users": 0}},
            {"history_remove": {}},
            not_available(),
            error(104, "not found"),
            error(104, "not found"),
            error(104, "not found"),
            error(104, "not found"),
        ]});
        assert_eq!(server.call("batch", body).await, expected);
        let channels = server
            .publications()
            .into_iter()
            .map(|push| push["channel"].clone());
        assert_eq!(channels.collect::<Vec<_>>(), ["test1", "test2"]);
    }
    // Centrifugo leaves out an empty list.
    for body in [
        json!({}),
        json!({"commands": null}),
        json!({"commands": []}),
    ] {
        assert_eq!(server.call("batch", body).await, json!({"replies": []}));
    }
    // Centrifugo runs only one of them.
    let body = r#"{"commands":[{"publish":{"channel":"test1","data":1},"info":{}}]}"#;
    assert_eq!(server.post("batch", body).await.0, 400);
    assert!(server.received().is_empty());
}

/// A request to every method that would succeed with a key that has no limits.
fn valid_requests() -> [(ApiMethod, Value); 13] {
    let channel = |name: &str| json!({"channel": name});
    [
        (ApiMethod::Publish, json!({"channel": "chat:1", "data": 1})),
        (
            ApiMethod::Broadcast,
            json!({"channels": ["chat:1"], "data": 1}),
        ),
        (ApiMethod::Subscribe, channel("chat:1")),
        (ApiMethod::Unsubscribe, channel("chat:1")),
        (ApiMethod::Disconnect, json!({})),
        (ApiMethod::Refresh, json!({})),
        (ApiMethod::Presence, channel("with_presence:1")),
        (ApiMethod::PresenceStats, channel("with_presence:1")),
        (ApiMethod::History, channel("with_history:1")),
        (ApiMethod::HistoryRemove, channel("with_history:1")),
        (ApiMethod::Info, json!({})),
        (ApiMethod::Status, json!({"ids": ["42"]})),
        (ApiMethod::StatusUpdate, json!({"id": "42", "hidden": true})),
    ]
}

/// Sends the request alone and in a batch, and returns whether the key allows it. Checks that a
/// request that is not allowed does nothing.
async fn is_allowed(server: &mut Server, method: ApiMethod, request: &Value) -> bool {
    let name = method.name();
    let (mut alone, effects) = server.call_on_shard(name, request.clone()).await;
    let mut command = json!({});
    command[name] = request.clone();
    let batch = json!({"commands": [command]});
    let (mut in_batch, effects_in_batch) = server.call_on_shard("batch", batch).await;
    let mut reply = in_batch["replies"][0].take();
    if method == ApiMethod::Broadcast && alone.get("error").is_none() {
        alone = alone["result"]["responses"][0].take();
        reply = reply[name]["responses"][0].take();
    }
    let is_allowed = alone != denied();
    assert_eq!(reply != denied(), is_allowed, "{name}");
    let has_effects = !effects.is_empty() || !effects_in_batch.is_empty();
    assert!(is_allowed || !has_effects, "{name}");
    is_allowed
}

#[tokio::test]
async fn a_key_may_call_only_its_methods() {
    for allowed in ApiMethod::ALL {
        let mut server = Server::new(&format!("methods = ['{}']", allowed.name()));
        server.node.join("chat:1", 0);
        for (method, request) in valid_requests() {
            let is_allowed = is_allowed(&mut server, method, &request).await;
            assert_eq!(is_allowed, method == allowed, "{method:?} with {allowed:?}");
        }
        if allowed != ApiMethod::Channels {
            assert_eq!(server.call("channels", json!({})).await, denied());
        }
    }
}

#[tokio::test]
async fn a_key_may_reach_only_its_namespaces() {
    let mut server = Server::new("namespaces = ['chat', 'with_history']");
    server.node.join("chat:1", 0);
    server.node.join("a", 0);
    for (method, request) in valid_requests() {
        let expected = !matches!(
            method,
            ApiMethod::Disconnect
                | ApiMethod::Refresh
                | ApiMethod::Info
                | ApiMethod::Status
                | ApiMethod::StatusUpdate
                | ApiMethod::Presence
                | ApiMethod::PresenceStats
        );
        let is_allowed = is_allowed(&mut server, method, &request).await;
        assert_eq!(is_allowed, expected, "{method:?}");
    }
    for channel in ["a", "chat", "x:1", ""] {
        let request = json!({"channel": channel, "data": 1});
        assert!(
            !is_allowed(&mut server, ApiMethod::Publish, &request).await,
            "{channel}"
        );
    }
    // A feed belongs to the namespace that it is about.
    let subscribe = json!({"channel": "activity:chat:1", "user": "42"});
    assert!(is_allowed(&mut server, ApiMethod::Subscribe, &subscribe).await);
    for channel in ["activity:a", "activity", "status"] {
        let subscribe = json!({"channel": channel, "user": "42"});
        let is_allowed = is_allowed(&mut server, ApiMethod::Subscribe, &subscribe).await;
        assert!(!is_allowed, "{channel}");
    }
    let body = json!({"channels": ["a", "chat:1"], "data": 1});
    let expected = json!({"result": {"responses": [denied(), {"result": {}}]}});
    assert_eq!(server.call("broadcast", body).await, expected);
    assert_eq!(server.publications().len(), 1);
}

#[tokio::test]
async fn reports_health_without_a_key() {
    let server = Server::new("");
    for path in ["/health/live", "/health/ready"] {
        let request = Request::get(path).body(Body::empty()).unwrap();
        assert_eq!(server.send(request).await, (200, String::new()));
    }
}
