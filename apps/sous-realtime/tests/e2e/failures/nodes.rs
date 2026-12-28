//! A node dies, hangs or stops, while the others go on.

use std::{
    future::pending,
    time::{Duration, Instant},
};

use axum::Router;
use futures_util::future::join_all;
use serde_json::json;
use tokio::{join, task::spawn_blocking, time::sleep};

use super::{GIVE_UP_TIME, Seen, config, present, text, two_nodes, visit, wait_until_ready};
use crate::support::{
    Client, Event, Reader, Redis, WebhookBackend, publish_numbers, seconds_from_now, serve,
    wait_until,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn nobody_stays_when_their_node_was_killed() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let (visitor, observer) = visit(&second, &first).await;
    let mut reader = Reader::start(&[&second, &first], "news").await;
    let mut published = publish_numbers(&[&first, &second], "news", 1..=10).await;

    second.kill();
    let killed = Instant::now();
    // The node was heard at most three seconds before that.
    let last_sign = seconds_from_now(-5)..=seconds_from_now(1);
    published.extend(publish_numbers(&[&first], "news", 11..=20).await);
    reader.read_until(20).await;
    reader.assert_has_everything(&published);

    let left = ("leave", visitor.id.clone());
    observer
        .wait_until("the visitor is gone", |seen| {
            seen.is_gone() && seen.news.contains(&left)
        })
        .await;
    // 15 seconds of silence, and then up to 3 each until the other node gives it up and clears up.
    assert!(
        killed.elapsed() < Duration::from_secs(24),
        "{:?}",
        killed.elapsed()
    );
    let result = first.result("status", json!({ "ids": ["ann"] })).await;
    let ann = &result["statuses"]["ann"];
    assert_eq!(ann["status"], "offline");
    let last_active = ann["last_active"].as_i64().unwrap();
    assert!(last_sign.contains(&last_active), "{last_active}");
    assert_eq!(present(&first).await.len(), 1);
    let stats = first
        .result("presence_stats", json!({ "channel": "room:1" }))
        .await;
    assert_eq!(stats, json!({ "num_clients": 1, "num_users": 1 }));
    let info = first.result("info", json!({})).await;
    assert_eq!(info["nodes"].as_array().unwrap().len(), 1);
    first.result("channels", json!({})).await;
}

/// There can be more of them than another node clears up at once. They also come together.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn all_who_went_with_their_node_leave_their_channel() {
    const CLIENTS: usize = 250;
    const USERS: usize = 50;
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let stats = async || {
        let request = json!({ "channel": "room:1" });
        first.result("presence_stats", request).await
    };
    let clients = (0..CLIENTS).map(async |number| {
        let user = format!("robot{}", number % USERS);
        let mut client = Client::connect_as(second.address(), &user).await;
        client.subscribe("room:1").await;
        client
    });
    let _clients = join_all(clients).await;
    let of_all = json!({ "num_clients": CLIENTS, "num_users": USERS });
    assert_eq!(stats().await, of_all);
    let mut expected = present(&first).await;
    assert_eq!(expected.len(), CLIENTS);

    let mut observer = Client::connect_as(first.address(), "ann").await;
    observer.patience = GIVE_UP_TIME;
    observer.subscribe("room:1").await;
    assert!(observer.push().await["join"].is_object(), "its own join");
    second.kill();
    let mut left = Vec::new();
    while left.len() < CLIENTS {
        let push = observer.push().await;
        left.push(text(&push["leave"]["info"]["client"]));
    }
    expected.sort();
    left.sort();
    assert_eq!(left, expected);
    let of_observer = json!({ "num_clients": 1, "num_users": 1 });
    assert_eq!(stats().await, of_observer);
    assert_eq!(present(&first).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_node_that_hangs_shows_everything_again() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let (visitor, observer) = visit(&second, &first).await;
    let mut reader = Reader::start(&[&second], "news").await;

    second.pause();
    let left = ("leave", visitor.id.clone());
    observer
        .wait_until("the visitor is gone", |seen| {
            seen.is_gone() && seen.news.contains(&left)
        })
        .await;
    let published = publish_numbers(&[&first], "news", 1..=10).await;
    second.resume();
    observer
        .wait_until("the visitor is active", Seen::is_active)
        .await;
    let is_present = async || present(&first).await.contains(&visitor.id);
    wait_until("the visitor is present", is_present).await;
    reader.read_until(10).await;
    reader.assert_has_everything(&published);
    assert_eq!(
        reader.count(&Event::Subscribed),
        1,
        "the connection has not stayed"
    );
    let joined = ("join", visitor.id.clone());
    observer
        .wait_until("the visitor has joined", |seen| {
            seen.news.last() == Some(&joined)
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn clients_move_from_a_node_that_stops_and_miss_nothing() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let servers = [&second, &first];
    let mut readers = join_all((0..10).map(|_| Reader::start(&servers, "news"))).await;
    let stop = async {
        sleep(Duration::from_millis(100)).await;
        second.request_stop();
    };
    let publisher = [&first];
    let (published, ()) = join!(publish_numbers(&publisher, "news", 1..=2000), stop);
    for reader in &mut readers {
        reader.read_until(2000).await;
        reader.assert_has_everything(&published);
    }
    wait_until_ready(&first, true).await;
    let mut client = Client::connect(first.address()).await;
    client.subscribe("news").await;
}

/// Others do not have to find out that it is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_node_that_stops_says_so() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let (visitor, observer) = visit(&second, &first).await;
    spawn_blocking(|| second.stop()).await.unwrap();
    let info = first.result("info", json!({})).await;
    assert_eq!(info["nodes"].as_array().unwrap().len(), 1);
    first.result("channels", json!({})).await;
    first.result("disconnect", json!({ "user": "ann" })).await;
    let stopped = Instant::now();
    observer
        .wait_until("the visitor is gone", Seen::is_gone)
        .await;
    assert!(stopped.elapsed() < Duration::from_secs(10));
    drop(visitor);
}

/// That is how it is while nodes get a new configuration one after the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn nodes_can_disagree_about_the_history_of_a_channel() {
    let redis = Redis::start().await;
    let new = config().on_one_node().with_redis(&redis.url());
    let old = new
        .clone()
        .set("NAMESPACES", "[default]\nsubscribe = \"everyone\"");
    let (new, old) = join!(new.start(), old.start());
    let mut clients = Vec::new();
    for server in [&new, &old] {
        let mut client = Client::connect(server.address()).await;
        client.subscribe("news").await;
        clients.push(client);
    }
    for (number, server) in [&new, &old, &new].into_iter().enumerate() {
        server.publish("news", number).await;
        for client in &mut clients {
            assert_eq!(client.publication().await.1, number);
        }
    }
}

/// The number of events that nodes are sending.
async fn count_taken_events(redis: &Redis) -> usize {
    let keys: Vec<String> = redis.command("KEYS *:events:taken").await;
    match keys.first() {
        Some(key) => redis.command(&format!("ZCARD {key}")).await,
        None => 0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn the_backend_learns_who_went_with_a_killed_node() {
    let redis = Redis::start().await;
    let backend = WebhookBackend::default();
    let config = backend.start().await.on_one_node();
    let config = config.with_redis(&redis.url());
    let (_first, second) = join!(config.clone().start(), config.start());
    let mut robot = Client::connect_as(second.address(), "robot").await;
    robot.subscribe("room").await;
    let (online, occupied) = (&["user.online"][..], &["channel.occupied"][..]);
    backend
        .learns(&[("robot", online), ("room", occupied)])
        .await;
    // Otherwise the others leave these to the node for a minute.
    let are_sent = async || count_taken_events(&redis).await == 0;
    wait_until("the node knows that it has sent all events", are_sent).await;

    second.kill();
    let user = &["user.online", "user.offline"][..];
    let channel = &["channel.occupied", "channel.empty"][..];
    backend
        .learns_within(GIVE_UP_TIME, &[("robot", user), ("room", channel)])
        .await;
}

/// Nobody knows whether the backend has got what was on its way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn another_node_sends_the_events_that_a_killed_node_was_sending() {
    let redis = Redis::start().await;
    let backend = WebhookBackend::default();
    let config = backend.start().await.on_one_node();
    let config = config.with_redis(&redis.url());
    let never_answers = serve(Router::new().fallback(pending::<()>)).await;
    let second = config.clone().set("WEBHOOK_URL", never_answers);
    let second = second.start().await;
    let mut robot = Client::connect_as(second.address(), "robot").await;
    robot.subscribe("room").await;
    let mut other = Client::connect_as(second.address(), "other").await;
    other.subscribe("left").await;
    let are_taken = async || count_taken_events(&redis).await == 4;
    wait_until("the node sends all events", are_taken).await;

    // Some of them are still true afterwards.
    let first = config.start().await;
    let mut robot = Client::connect_as(first.address(), "robot").await;
    robot.subscribe("room").await;
    second.kill();
    // Others leave them to the node for a minute.
    backend
        .learns_within(
            Duration::from_secs(80),
            &[
                ("robot", &["user.online"]),
                ("room", &["channel.occupied"]),
                ("other", &["user.offline"]),
                ("left", &["channel.empty"]),
            ],
        )
        .await;
}
