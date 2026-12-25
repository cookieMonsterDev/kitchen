//! The connections of clients break, or clients are too slow.

use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::{
    join,
    net::{TcpSocket, TcpStream},
    time::sleep,
};

use super::config;
use crate::support::{Client, Event, Random, Reader, Server, publish_numbers};

const SEED: u64 = 20_261_225;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_whose_connections_break_miss_nothing() {
    let server = config().start().await;
    // With several nodes, they come back to another one.
    let servers = [&server, &server];
    let mut readers = join_all((0..10).map(|_| Reader::start(&servers, "news"))).await;
    let mut random = Random::new(SEED);
    let has_enough = Cell::new(false);
    let cut = async {
        let count = |reader: &Reader| reader.count(&Event::Subscribed);
        while readers.iter().map(count).sum::<usize>() < 200 {
            sleep(Duration::from_millis(random.below(20) as u64)).await;
            random.one_of(&readers).cut();
        }
        has_enough.set(true);
    };
    let publish = async {
        let mut published = Vec::new();
        while !has_enough.get() {
            let next = published.len() as u64 + 1;
            published.extend(publish_numbers(&[&server], "news", next..next + 20).await);
        }
        published
    };
    let (published, ()) = join!(publish, cut);
    for reader in &mut readers {
        reader.read_until(published.len() as u64).await;
        assert_eq!(reader.messages(), published);
        assert_eq!(reader.count(&Event::Gap), 0);
    }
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
    assert_eq!(server.count_subscribers("plain:1").await, 1);
    drop(slow);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_was_too_slow_recovers() {
    let server = config().on_one_node().start().await;
    let mut reader = Reader::start(&[&server], "news").await;
    let mut slow = connect_narrow(&server, "news").await;
    slow.subscribe("plain:1").await;
    let mut last = 0_u64;
    // The system takes megabytes for the client before anything waits in the server. Large messages
    // fill that, in another channel, because a client can only recover a limited size.
    let filler = json!({ "channel": "plain:1", "data": "a".repeat(50_000) });
    while server.count_subscribers("news").await == 2 {
        let publications =
            (1..=10).map(|number| json!({ "channel": "news", "data": last + number }));
        publish_batch(&server, publications.chain([filler.clone()])).await;
        last += 10;
        assert!(last < 10_000, "nobody was too slow");
    }
    let mut offset = 0;
    let end = loop {
        match slow.next_or_closed().await {
            Ok(message) if message["push"]["channel"] == "news" => {
                offset += 1;
                assert_eq!(message["push"]["pub"]["offset"], offset);
            }
            Ok(_) => {}
            Err(end) => break end,
        }
    };
    assert_eq!(end, (3008, "slow".to_owned()));
    assert!(offset < last, "it missed nothing");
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
