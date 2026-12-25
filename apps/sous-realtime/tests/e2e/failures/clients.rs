//! The connections of clients break, or clients are too slow.

use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::{
    net::{TcpSocket, TcpStream},
    select,
    time::sleep,
};

use super::config;
use crate::support::{Client, Event, Random, Reader, Server, publish_numbers};

const SEED: u64 = 20_261_225;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_whose_connections_break_miss_nothing() {
    const LAST: u64 = 3000;
    let server = config().start().await;
    // With several nodes, they come back to another one.
    let servers = [&server, &server];
    let mut readers = join_all((0..10).map(|_| Reader::start(&servers, "news"))).await;
    let mut random = Random::new(SEED);
    let cut = async {
        loop {
            sleep(Duration::from_millis(random.below(20) as u64)).await;
            random.one_of(&readers).cut();
        }
    };
    let servers = [&server];
    let published = select! {
        published = publish_numbers(&servers, "news", 1..=LAST) => published,
        () = cut => unreachable!(),
    };
    let mut subscriptions = 0;
    for reader in &mut readers {
        reader.read_until(LAST).await;
        assert_eq!(reader.messages(), published);
        assert_eq!(reader.count(&Event::Gap), 0);
        subscriptions += reader.count(&Event::Subscribed);
    }
    assert!(subscriptions > 50, "{subscriptions}");
}

/// Connects a client for which the system keeps little that it has not read.
async fn connect_narrow(server: &Server, channel: &str) -> Client {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let address = server.address().to_owned();
    let stream: TcpStream = socket.connect(address.parse().unwrap()).await.unwrap();
    let mut client = Client::open_on(stream, &address).await;
    client.result("connect", json!({})).await;
    client.subscribe(channel).await;
    client
}

async fn publish_batch(server: &Server, publications: impl Iterator<Item = Value>) {
    let commands = publications.map(|publication| json!({ "publish": publication }));
    let batch = json!({ "commands": commands.collect::<Vec<_>>() });
    let answer = server.call("batch", batch).await;
    for reply in answer["replies"].as_array().unwrap() {
        assert!(reply["publish"].is_object(), "{reply}");
    }
}

/// The number of subscriptions, which end as soon as the server gives a client up.
async fn count_subscriptions(server: &Server) -> u64 {
    let info = server.result("info", json!({})).await;
    info["nodes"][0]["num_subs"].as_u64().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_clients_cost_little_memory_and_delay_nobody() {
    const SLOW: u64 = 20;
    const MESSAGE_BYTES: usize = 50_000;
    let server = config().on_one_node().start().await;
    let mut fast = Client::connect(server.address()).await;
    fast.subscribe("plain:1").await;
    let data = "a".repeat(MESSAGE_BYTES);
    let mut slowest = Duration::ZERO;
    let mut publish = async |batches: usize| {
        for _ in 0..batches {
            let start = Instant::now();
            let publication = json!({ "channel": "plain:1", "data": data });
            publish_batch(&server, (0..20).map(|_| publication.clone())).await;
            for _ in 0..20 {
                assert_eq!(fast.publication().await.1, *data);
            }
            slowest = slowest.max(start.elapsed());
        }
    };
    publish(10).await;
    let connect = (0..SLOW).map(|_| connect_narrow(&server, "plain:1"));
    let slow = join_all(connect).await;
    let before = server.memory();
    // Each of them would need 100 MB.
    publish(100).await;
    let grown = server.memory().saturating_sub(before);
    assert!(grown < 40_000_000, "{grown} bytes");
    assert!(slowest < Duration::from_secs(2), "{slowest:?}");
    assert_eq!(count_subscriptions(&server).await, 1);
    drop(slow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_was_too_slow_recovers() {
    let server = config().on_one_node().start().await;
    let mut reader = Reader::start(&[&server], "news").await;
    let mut slow = connect_narrow(&server, "news").await;
    let mut last = 0_u64;
    while count_subscriptions(&server).await == 2 {
        let publications =
            (1..=500).map(|number| json!({ "channel": "news", "data": last + number }));
        publish_batch(&server, publications).await;
        last += 500;
        assert!(last < 1_000_000, "nobody was too slow");
    }
    let mut offset = 0;
    let end = loop {
        match slow.next_or_closed().await {
            Ok(message) => {
                offset += 1;
                assert_eq!(message["push"]["pub"]["offset"], offset);
            }
            Err(end) => break end,
        }
    };
    assert_eq!(end, (3008, "slow".to_owned()));
    reader.read_until(last).await;
    assert_eq!(reader.numbers(), Vec::from_iter(1..=last));
    let epoch = &reader.messages()[0].epoch;
    let request = json!({
        "channel": "news", "recover": true, "offset": offset, "epoch": epoch,
    });
    let mut client = Client::connect(server.address()).await;
    let result = client.result("subscribe", request).await;
    assert_eq!(result["recovered"], true, "after {offset} of {last}");
    let missed = result["publications"].as_array().unwrap();
    let offsets = missed
        .iter()
        .map(|missed| missed["offset"].as_u64().unwrap());
    assert!(offsets.eq(offset + 1..=last));
}
