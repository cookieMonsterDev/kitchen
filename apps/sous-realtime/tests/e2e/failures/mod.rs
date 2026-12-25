//! What clients notice when something breaks: Redis, a node, a connection, or a client itself.
//!
//! In a channel with a history they get every message once and in order, or learn that they could
//! not. A [`Reader`](crate::support::Reader) checks that all the time.

mod clients;
mod malformed;
mod nodes;
mod redis;

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{join, task::JoinHandle, time::sleep};

use crate::support::{Client, Reader, Server, ServerConfig, token, wait_until};

/// `news` has a history that is long enough for everything that a test publishes, and `plain:1` has
/// none.
const NAMESPACES: &str = "[default]
    subscribe = \"everyone\"
    read_history = \"everyone\"
    history_size = 100000
    history_ttl = \"10m\"
    max_recovered = 100000
    [plain]
    subscribe = \"everyone\"
    [room]
    subscribe = \"everyone\"
    history_size = 10
    history_ttl = \"10m\"
    presence = true
    join_leave = \"always\"
    [room.activity.typing]
    lifetime = \"10m\"";

/// More time than nodes need to give up one that is away.
const GIVE_UP_TIME: Duration = Duration::from_secs(40);

fn config() -> ServerConfig {
    ServerConfig::new()
        .set("NAMESPACES", NAMESPACES)
        .set("STATUSES", "online,away")
        .set("STATUS_OFFLINE_DELAY_SECONDS", 1)
        .set("WATCH_STATUSES", "everyone")
        // Most clients of these tests do not answer pings.
        .set("PING_INTERVAL_SECONDS", 600)
        .set("LOG", "info")
}

/// Two nodes that share a Redis.
async fn two_nodes(url: &str) -> (Server, Server) {
    let config = config().on_one_node().with_redis(url);
    join!(config.clone().start(), config.start())
}

/// The code of the error, if a call of the server API fails.
async fn error(server: &Server, method: &str, request: Value) -> Option<u64> {
    server.call(method, request).await["error"]["code"].as_u64()
}

async fn wait_until_ready(server: &Server, is_ready: bool) {
    let status = if is_ready { 200 } else { 503 };
    let has_status = async || server.status("/health/ready").await == Some(status);
    wait_until("the right answer of the health check", has_status).await;
    assert_eq!(server.status("/health/live").await, Some(200));
}

/// Somebody who is in a channel, does something there and has a status, until this is dropped. Like an
/// SDK, the client subscribes again when the server asks for it.
struct Visitor {
    id: String,
    task: JoinHandle<()>,
}

impl Visitor {
    async fn enter(server: &Server) -> Self {
        let connect = json!({ "token": token(&json!({ "sub": "ann" })) });
        let (mut client, result) = Client::connect_with(server.address(), connect).await;
        act(&mut client).await;
        client.patience = Duration::MAX;
        let stay = async move {
            loop {
                let push = client.push().await;
                if push["unsubscribe"].is_object() {
                    assert_eq!(push["unsubscribe"]["code"], 2500);
                    act(&mut client).await;
                }
            }
        };
        Self {
            id: text(&result["client"]),
            task: tokio::spawn(stay),
        }
    }
}

async fn act(client: &mut Client) {
    client.subscribe("room:1").await;
    let typing = json!({ "channel": "room:1", "kind": "typing" });
    client.rpc("activity:set", typing).await.unwrap();
}

impl Drop for Visitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Somebody who looks at a [`Visitor`], until this is dropped.
struct Observer {
    seen: Arc<Mutex<Seen>>,
    task: JoinHandle<()>,
}

/// What an [`Observer`] knows.
#[derive(Clone, Debug, Default)]
struct Seen {
    /// How many are typing.
    typing: u64,
    /// The status and all that came after it.
    statuses: Vec<String>,
    /// The clients that have joined and left, in this order.
    news: Vec<(&'static str, String)>,
}

impl Seen {
    fn has(&self, typing: u64, status: &str) -> bool {
        self.typing == typing && self.statuses.last().unwrap() == status
    }

    fn is_active(&self) -> bool {
        self.has(1, "online")
    }

    fn is_gone(&self) -> bool {
        self.has(0, "offline")
    }
}

impl Observer {
    async fn start(server: &Server) -> Self {
        let mut client = Client::connect(server.address()).await;
        client.patience = Duration::MAX;
        let mut seen = Seen::default();
        client.subscribe("room:1").await;
        seen.typing = follow(&mut client).await;
        let watch = json!({ "channel": "status", "data": { "ids": ["ann"] } });
        let state = client.result("subscribe", watch).await;
        seen.statuses = vec![text(&state["data"]["ann"]["status"])];
        let seen = Arc::new(Mutex::new(seen));
        let shared = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            loop {
                let push = client.push().await;
                observe(&mut client, &shared, &push).await;
            }
        });
        Self { seen, task }
    }

    fn seen(&self) -> Seen {
        self.seen.lock().unwrap().clone()
    }

    async fn wait_until(&self, what: &str, is_right: impl Fn(&Seen) -> bool) {
        // A node that is silent is given up after 15 seconds, and it takes some more to notice that
        // Redis hangs.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !is_right(&self.seen()) {
            assert!(!self.task.is_finished(), "the observer has failed");
            assert!(
                Instant::now() < deadline,
                "still not: {what}, but {:?}",
                self.seen()
            );
            sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn follow(client: &mut Client) -> u64 {
    let feed = json!({ "channel": "activity:room:1" });
    let state = client.result("subscribe", feed).await;
    state["data"]["typing"]["count"].as_u64().unwrap_or(0)
}

async fn observe(client: &mut Client, seen: &Mutex<Seen>, push: &Value) {
    let data = &push["pub"]["data"];
    let is_over = push["unsubscribe"].is_object();
    assert!(!is_over || push["unsubscribe"]["code"] == 2500, "{push}");
    match push["channel"].as_str().unwrap() {
        "activity:room:1" if is_over => {
            let typing = follow(client).await;
            seen.lock().unwrap().typing = typing;
        }
        "activity:room:1" => {
            seen.lock().unwrap().typing = data["typing"]["count"].as_u64().unwrap();
        }
        "status" => {
            let status = text(&data["ann"]["status"]);
            seen.lock().unwrap().statuses.push(status);
        }
        "room:1" if is_over => client.subscribe("room:1").await,
        "room:1" => {
            let is_join = push["join"].is_object();
            let kind = if is_join { "join" } else { "leave" };
            let id = text(&push[kind]["info"]["client"]);
            seen.lock().unwrap().news.push((kind, id));
        }
        other => panic!("{other}: {push}"),
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

/// Somebody who is active on one node, and somebody on another one who sees that.
async fn visit(server: &Server, other: &Server) -> (Visitor, Observer) {
    let visitor = Visitor::enter(server).await;
    let observer = Observer::start(other).await;
    observer
        .wait_until("the visitor is active", Seen::is_active)
        .await;
    (visitor, observer)
}

/// One reader of the channel on each of the servers.
async fn read_each(servers: [&Server; 2], channel: &str) -> [Reader; 2] {
    let [first, second] = servers.map(|server| [server]);
    join!(
        Reader::start(&first, channel),
        Reader::start(&second, channel)
    )
    .into()
}

/// The IDs of the clients in a channel.
async fn present(server: &Server) -> Vec<String> {
    let presence = server
        .result("presence", json!({ "channel": "room:1" }))
        .await;
    let clients = presence["presence"].as_object().unwrap();
    clients.keys().cloned().collect()
}

/// The true status of the [`Visitor`].
async fn status(server: &Server) -> String {
    let result = server.result("status", json!({ "ids": ["ann"] })).await;
    text(&result["statuses"]["ann"]["status"])
}
