//! What a channel remembers, and how clients catch up with it.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::support::{Client, Server, ServerConfig, StreamClient};

const WITH_HISTORY: &str = "[default]
    subscribe = \"everyone\"
    read_history = \"everyone\"
    history_size = 5
    history_ttl = \"60s\"
    [short]
    subscribe = \"everyone\"
    history_size = 100
    history_ttl = \"1s\"
    [long]
    subscribe = \"everyone\"
    history_size = 10000
    history_ttl = \"60s\"
    max_recovered = 10000
    [few]
    subscribe = \"everyone\"
    history_size = 100
    history_ttl = \"60s\"
    max_recovered = 2
    [none]
    subscribe = \"everyone\"
    [unrecoverable]
    subscribe = \"everyone\"
    recovery = false
    history_size = 5
    history_ttl = \"60s\"";

async fn start() -> Server {
    let config = ServerConfig::new().set("NAMESPACES", WITH_HISTORY);
    // The clients of these tests send many commands at once.
    let config = config.set("MAX_COMMANDS_PER_SECOND", 100_000);
    config.start().await
}

/// The data and the offsets of the publications in a result.
fn publications(result: &Value) -> Vec<(Value, u64)> {
    let publications = result["publications"].as_array();
    let publications = publications.into_iter().flatten();
    publications
        .map(|publication| {
            let offset = publication["offset"].as_u64().unwrap();
            (publication["data"].clone(), offset)
        })
        .collect()
}

fn offsets(result: &Value) -> Vec<u64> {
    let publications = publications(result).into_iter();
    publications.map(|(_, offset)| offset).collect()
}

fn numbers(range: std::ops::RangeInclusive<u64>) -> Vec<(Value, u64)> {
    range.map(|number| (json!(number), number)).collect()
}

/// Asks to go on after a position.
fn recovery(channel: &str, offset: u64, epoch: &Value) -> Value {
    json!({
        "channel": channel, "recover": true, "offset": offset, "epoch": epoch,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_reads_the_history() {
    let server = start().await;
    let mut client = Client::connect(server.address()).await;
    for number in 1..=7 {
        server.publish("news", number).await;
    }
    let position = client.result("history", json!({ "channel": "news" })).await;
    assert_eq!(position["offset"], 7);
    assert!(publications(&position).is_empty());
    let epoch = &position["epoch"];

    let since = |offset: u64| json!({ "offset": offset, "epoch": epoch });
    for (request, expected) in [
        // The first two are gone.
        (json!({ "limit": -1 }), numbers(3..=7)),
        (json!({ "limit": 2 }), numbers(3..=4)),
        (json!({ "limit": 2, "since": since(4) }), numbers(5..=6)),
        (json!({ "limit": 9, "since": since(7) }), vec![]),
        (json!({ "limit": 9, "since": since(u64::MAX) }), vec![]),
        (
            json!({ "limit": 1, "since": since(u64::MAX), "reverse": true }),
            numbers(7..=7),
        ),
        (
            json!({ "limit": 2, "reverse": true }),
            vec![(json!(7), 7), (json!(6), 6)],
        ),
    ] {
        let mut request = request;
        request["channel"] = json!("news");
        let result = client.result("history", request.clone()).await;
        assert_eq!(publications(&result), expected, "{request}");
        assert_eq!((&result["offset"], &result["epoch"]), (&json!(7), epoch));
        assert_eq!(server.result("history", request).await, result);
    }

    let other_epoch = json!({ "channel": "news", "since": { "offset": 1, "epoch": "x" } });
    assert_eq!(client.error("history", other_epoch).await, 112);
    for (channel, code) in [("long:1", 103), ("none:1", 108), ("unknown:1", 102)] {
        let request = json!({ "channel": channel });
        assert_eq!(client.error("history", request).await, code, "{channel}");
    }

    let news = json!({ "channel": "news" });
    server.result("history_remove", news.clone()).await;
    let result = client
        .result("history", json!({ "channel": "news", "limit": 9 }))
        .await;
    let emptied = json!({ "publications": [], "offset": 7, "epoch": epoch });
    assert_eq!(result, emptied);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_comes_back_gets_what_it_missed() {
    let server = start().await;
    let mut client = Client::connect(server.address()).await;
    server.publish("news", 1).await;
    let result = client
        .result("subscribe", json!({ "channel": "news" }))
        .await;
    let epoch = &result["epoch"];
    let expected = json!({
        "recoverable": true, "positioned": true, "epoch": epoch, "offset": 1,
    });
    assert_eq!(result, expected);
    server.publish("news", 2).await;
    assert_eq!(
        client.push().await["pub"],
        json!({ "data": 2, "offset": 2 })
    );
    drop(client);
    for number in 3..=6 {
        server.publish("news", number).await;
    }

    let mut client = Client::connect(server.address()).await;
    let result = client.result("subscribe", recovery("news", 2, epoch)).await;
    assert_eq!(publications(&result), numbers(3..=6));
    assert_eq!(result["recovered"], true);
    assert_eq!(result["was_recovering"], true);
    server.publish("news", 7).await;
    assert_eq!(client.push().await["pub"]["offset"], 7);

    // Offset 2 is not there any more, and nobody knows the other epoch.
    for request in [recovery("news", 1, epoch), recovery("news", 7, &json!("x"))] {
        let mut client = Client::connect(server.address()).await;
        let result = client.result("subscribe", request.clone()).await;
        assert_eq!(result["recovered"], Value::Null, "{result}");
        assert_eq!(result["was_recovering"], true);
        assert_eq!((&result["offset"], &result["epoch"]), (&json!(7), epoch));
        assert!(publications(&result).is_empty());

        let mut client = Client::connect(server.address()).await;
        let mut request = request;
        // Some clients would rather start again than have a gap.
        request["flag"] = json!(2);
        assert_eq!(client.error("subscribe", request).await, 112);
        // It is not half subscribed.
        client.subscribe("news").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_missed_too_much_cannot_recover() {
    let server = start().await;
    for number in 1..=5 {
        server.publish("few:1", number).await;
    }
    for (offset, is_recovered) in [(2, None), (3, Some(true))] {
        let mut client = Client::connect(server.address()).await;
        let request = recovery("few:1", offset, &json!(""));
        let result = client.result("subscribe", request).await;
        assert_eq!(result["recovered"].as_bool(), is_recovered, "{result}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_missed_too_many_bytes_cannot_recover() {
    let config = ServerConfig::new().set("NAMESPACES", WITH_HISTORY);
    let server = config.set("MAX_WAITING_BYTES", 2000).start().await;
    for size in [1000, 1000, 500, 500, 2500] {
        server.publish("news", "x".repeat(size)).await;
        let offset = server.result("history", json!({ "channel": "news" })).await["offset"].take();
        let mut client = Client::connect(server.address()).await;
        let request = recovery(
            "news",
            offset.as_u64().unwrap().saturating_sub(2),
            &json!(""),
        );
        let result = client.result("subscribe", request).await;
        // It has missed the last two, or one when there is only one.
        let is_recovered = match offset.as_u64() {
            Some(1 | 3 | 4) => Some(true),
            _ => None,
        };
        assert_eq!(result["recovered"].as_bool(), is_recovered, "{result}");
    }
}

/// Clients come back to all their channels at once. What they get then does not make them too slow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_can_recover_many_channels_at_once() {
    const CHANNELS: usize = 40;
    let config = ServerConfig::new().set("NAMESPACES", WITH_HISTORY);
    let server = config.set("MAX_WAITING_BYTES", 400_000).start().await;
    let data = "x".repeat(120_000);
    for number in 0..CHANNELS {
        for _ in 0..3 {
            server.publish(&number.to_string(), data.clone()).await;
        }
    }
    let commands: Vec<_> = (0..CHANNELS)
        .map(|number| {
            let request = recovery(&number.to_string(), 0, &json!(""));
            json!({ "id": 100 + number, "subscribe": request })
        })
        .collect();
    let mut client = Client::connect(server.address()).await;
    let message: Vec<_> = commands.iter().map(Value::to_string).collect();
    client.send_text(message.join("\n")).await;
    let mut stream = StreamClient::connect(server.address(), false).await;
    for command in &commands {
        assert_eq!(stream.send(command).await, 204);
    }
    // Without a reader, the server only goes on until the connections are full.
    sleep(Duration::from_millis(500)).await;
    let channels = server.result("channels", json!({})).await;
    let count = channels["channels"].as_object().unwrap().len();
    assert!(count < CHANNELS, "all replies wait in the server");
    for number in 0..CHANNELS {
        for reply in [client.next().await, stream.next().await] {
            assert_eq!(reply["id"], 100 + number);
            assert_eq!(offsets(&reply["subscribe"]), [1, 2, 3]);
        }
    }
}

/// Redis reads messages in batches, whose size follows from the messages before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_messages_can_follow_small_ones() {
    const SMALL: usize = 10;
    const LARGE: usize = 5000;
    let namespaces = "[default]
        subscribe = \"everyone\"
        read_history = \"everyone\"
        history_size = 100
        history_ttl = \"60s\"";
    let config = ServerConfig::new().set("NAMESPACES", namespaces);
    // Three large messages fit, with all small ones or without them.
    let server = config.set("MAX_WAITING_BYTES", 18_000).start().await;
    let publish = async |sizes: &[usize]| {
        for size in sizes {
            server.publish("news", "x".repeat(*size)).await;
        }
    };
    let recover = async |offset: u64| {
        let mut client = Client::connect(server.address()).await;
        let request = recovery("news", offset, &json!(""));
        let result = client.result("subscribe", request).await;
        (result["recovered"] == true, offsets(&result))
    };
    let mut client = Client::connect(server.address()).await;
    let mut read = async |since: u64, is_reverse: bool| {
        let since = json!({ "offset": since, "epoch": "" });
        let request =
            json!({ "channel": "news", "limit": -1, "since": since, "reverse": is_reverse });
        offsets(&client.result("history", request).await)
    };

    publish(&[SMALL; 30]).await;
    publish(&[LARGE; 3]).await;
    let all: Vec<_> = (1..=33).collect();
    assert_eq!(recover(0).await, (true, all.clone()));
    assert_eq!(read(0, false).await, all);

    publish(&[LARGE; 7]).await;
    assert_eq!(recover(0).await, (false, vec![]));
    assert_eq!(recover(37).await, (true, vec![38, 39, 40]));
    assert_eq!(read(0, false).await, all);
    assert_eq!(read(33, false).await, [34, 35, 36]);
    assert_eq!(read(41, true).await, [40, 39, 38]);

    // This one alone is too large, but a client gets at least one.
    publish(&[20_000, SMALL]).await;
    assert_eq!(read(40, false).await, [41]);
    assert_eq!(recover(40).await, (false, vec![]));
}

/// Whatever the client asks for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_can_have_a_history_without_recovery() {
    let server = start().await;
    let mut client = Client::connect(server.address()).await;
    let request = recovery("unrecoverable:1", 0, &json!(""));
    assert_eq!(client.result("subscribe", request).await, json!({}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_learns_that_the_history_was_too_short() {
    let server = start().await;
    let mut client = Client::connect(server.address()).await;
    let request = json!({ "channel": "short:1" });
    let epoch = client.result("subscribe", request).await["epoch"].take();
    server.publish("short:1", 1).await;
    drop(client);
    sleep(Duration::from_millis(1100)).await;

    let mut client = Client::connect(server.address()).await;
    let result = client
        .result("subscribe", recovery("short:1", 0, &epoch))
        .await;
    assert_eq!(result["recovered"], Value::Null, "{result}");
    assert_eq!((&result["offset"], &result["epoch"]), (&json!(1), &epoch));
    // This one has missed nothing.
    let mut client = Client::connect(server.address()).await;
    let result = client
        .result("subscribe", recovery("short:1", 1, &epoch))
        .await;
    assert_eq!(result["recovered"], true, "{result}");
}

/// Messages are too old one after the other, while new ones come.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_history_keeps_no_old_publications() {
    const COUNT: u64 = 15;
    let server = start().await;
    let started_at = Instant::now();
    let mut published = Vec::new();
    for number in 1..=COUNT {
        published.push(started_at.elapsed());
        server.publish("short:1", number).await;
        server.publish("short:2", number).await;
        sleep(Duration::from_millis(100)).await;
    }
    // Nobody has looked at this history before.
    let mut client = Client::connect(server.address()).await;
    let request = recovery("short:2", 1, &json!(""));
    let result = client.result("subscribe", request).await;
    assert_eq!(result["recovered"], Value::Null, "{result}");

    let before = started_at.elapsed();
    let request = json!({ "channel": "short:1", "limit": -1 });
    let history = server.result("history", request).await;
    let after = started_at.elapsed();
    let found = publications(&history);
    let first = found.first().unwrap().1;
    assert_eq!(found, numbers(first..=COUNT));
    // Each was published after its time here, and before that of the next one.
    let ttl = Duration::from_secs(1);
    let index = first as usize - 1;
    assert!(published[index + 1] + ttl > before, "{first} is too old");
    assert!(
        published[index - 1] + ttl < after,
        "{first} is not the first"
    );

    for (offset, is_recovered) in [(first - 2, None), (COUNT - 1, Some(true))] {
        let mut client = Client::connect(server.address()).await;
        let request = recovery("short:1", offset, &history["epoch"]);
        let result = client.result("subscribe", request).await;
        assert_eq!(result["recovered"].as_bool(), is_recovered, "{result}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broadcast_answers_in_the_order_of_its_channels() {
    let server = start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("long:same").await;
    let channels: Vec<_> = (0..40)
        .map(|number| match number % 4 {
            0 | 1 => "long:same".to_owned(),
            2 => format!("long:{number}"),
            _ => format!("unknown:{number}"),
        })
        .collect();
    let mut expected = 0;
    for data in 1..=3 {
        let broadcast = json!({ "channels": channels, "data": data });
        let result = server.result("broadcast", broadcast).await;
        let responses = result["responses"].as_array().unwrap();
        assert_eq!(responses.len(), channels.len());
        for (response, channel) in responses.iter().zip(&channels) {
            if channel.starts_with("unknown") {
                assert_eq!(response["error"]["code"], 102, "{channel}: {response}");
            } else if channel == "long:same" {
                expected += 1;
                assert_eq!(response["result"]["offset"], expected, "{response}");
            } else {
                assert_eq!(response["result"]["offset"], data, "{channel}: {response}");
            }
        }
    }
    for number in 0..expected {
        let (channel, data) = client.publication().await;
        assert_eq!((&*channel, data), ("long:same", json!(number / 20 + 1)));
    }
}

/// Publications come while a client catches up, and each must arrive once and in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catching_up_leaves_no_gap_while_others_publish() {
    const LAST: u64 = 6000;
    let server = std::sync::Arc::new(start().await);
    let publishing = tokio::spawn({
        let server = std::sync::Arc::clone(&server);
        async move {
            let commands: Vec<_> = (1..=LAST)
                .map(|number| json!({ "publish": { "channel": "long:1", "data": number } }))
                .collect();
            for some in commands.chunks(20) {
                server.call("batch", json!({ "commands": some })).await;
            }
        }
    });

    let come_and_go = || async {
        let (mut offset, mut epoch) = (0, json!(""));
        let mut turns = 0;
        while offset < LAST {
            turns += 1;
            let mut client = Client::connect(server.address()).await;
            let result = client
                .result("subscribe", recovery("long:1", offset, &epoch))
                .await;
            assert_eq!(result["recovered"], true, "{result}");
            epoch = result["epoch"].clone();
            let mut receive = |(data, received_offset): (Value, u64)| {
                offset += 1;
                assert_eq!((data, received_offset), (json!(offset), offset));
            };
            publications(&result).into_iter().for_each(&mut receive);
            for _ in 0..(LAST - received(&result)).min(50) {
                let push = client.push().await;
                let publication = &push["pub"];
                let offset = publication["offset"].as_u64().unwrap();
                receive((publication["data"].clone(), offset));
            }
        }
        turns
    };
    let turns = futures_util::future::join_all((0..8).map(|_| come_and_go())).await;
    publishing.await.unwrap();
    assert!(turns.iter().sum::<u32>() > 16, "{turns:?}");
}

/// The offset of a client after the result of `subscribe`.
fn received(result: &Value) -> u64 {
    let last = publications(result).last().map(|(_, offset)| *offset);
    last.unwrap_or_else(|| result["offset"].as_u64().unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_publication_is_accepted_once() {
    let server = start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    let publish = |data: u64, options: Value| {
        let mut request = options;
        request["channel"] = json!("news");
        request["data"] = json!(data);
        server.result("publish", request)
    };
    let first = publish(1, json!({ "idempotency_key": "a" })).await;
    assert_eq!(publish(2, json!({ "idempotency_key": "a" })).await, first);
    publish(3, json!({ "version": 5 })).await;
    publish(4, json!({ "version": 5 })).await;
    publish(5, json!({ "skip_history": true })).await;
    for expected in [
        json!({ "data": 1, "offset": 1 }),
        json!({ "data": 3, "offset": 2 }),
        json!({ "data": 5 }),
    ] {
        assert_eq!(client.push().await["pub"], expected);
    }
}
