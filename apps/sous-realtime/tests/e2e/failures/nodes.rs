//! A node dies, hangs or stops, while the others go on.

use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde_json::json;
use tokio::{join, task::spawn_blocking, time::sleep};

use super::{Seen, config, present, two_nodes, visit, wait_until_ready};
use crate::support::{Client, Event, Reader, Redis, publish_numbers, seconds_from_now, wait_until};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_stays_when_their_node_was_killed() {
    let Some(redis) = Redis::start().await else {
        return;
    };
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
    assert_eq!(reader.messages(), published);
    assert_eq!(reader.count(&Event::Gap), 0);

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_hangs_shows_everything_again() {
    let Some(redis) = Redis::start().await else {
        return;
    };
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
    assert_eq!(reader.messages(), published);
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
async fn clients_move_from_a_node_that_stops_and_miss_nothing() {
    let Some(redis) = Redis::start().await else {
        return;
    };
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
        assert_eq!(reader.messages(), published);
        assert_eq!(reader.count(&Event::Gap), 0);
    }
    wait_until_ready(&first, true).await;
    let mut client = Client::connect(first.address()).await;
    client.subscribe("news").await;
}

/// Others do not have to find out that it is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_stops_says_so() {
    let Some(redis) = Redis::start().await else {
        return;
    };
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
async fn nodes_can_disagree_about_the_history_of_a_channel() {
    let Some(redis) = Redis::start().await else {
        return;
    };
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
