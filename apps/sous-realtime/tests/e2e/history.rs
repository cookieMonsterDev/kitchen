//! What a channel remembers, and how clients catch up with it.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{Client, Server, ServerConfig};

const WITH_HISTORY: &str = "[default]
    subscribe = \"everyone\"
    read_history = \"everyone\"
    history_size = 5
    history_ttl = \"60s\"
    [short]
    subscribe = \"everyone\"
    history_size = 5
    history_ttl = \"1s\"
    [long]
    subscribe = \"everyone\"
    history_size = 10000
    history_ttl = \"60s\"
    max_recovered = 10000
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
    let mut client = Client::connect(&server.address).await;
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
    let mut client = Client::connect(&server.address).await;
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

    let mut client = Client::connect(&server.address).await;
    let result = client.result("subscribe", recovery("news", 2, epoch)).await;
    assert_eq!(publications(&result), numbers(3..=6));
    assert_eq!(result["recovered"], true);
    assert_eq!(result["was_recovering"], true);
    server.publish("news", 7).await;
    assert_eq!(client.push().await["pub"]["offset"], 7);

    // Offset 2 is not there any more, and nobody knows the other epoch.
    for request in [recovery("news", 1, epoch), recovery("news", 7, &json!("x"))] {
        let mut client = Client::connect(&server.address).await;
        let result = client.result("subscribe", request.clone()).await;
        assert_eq!(result["recovered"], Value::Null, "{result}");
        assert_eq!(result["was_recovering"], true);
        assert_eq!((&result["offset"], &result["epoch"]), (&json!(7), epoch));
        assert!(publications(&result).is_empty());

        let mut client = Client::connect(&server.address).await;
        let mut request = request;
        // Some clients would rather start again than have a gap.
        request["flag"] = json!(2);
        assert_eq!(client.error("subscribe", request).await, 112);
        // It is not half subscribed.
        client.subscribe("news").await;
    }
}

/// Whatever the client asks for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_can_have_a_history_without_recovery() {
    let server = start().await;
    let mut client = Client::connect(&server.address).await;
    let request = recovery("unrecoverable:1", 0, &json!(""));
    assert_eq!(client.result("subscribe", request).await, json!({}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_learns_that_the_history_was_too_short() {
    let server = start().await;
    let mut client = Client::connect(&server.address).await;
    let request = json!({ "channel": "short:1" });
    let epoch = client.result("subscribe", request).await["epoch"].take();
    server.publish("short:1", 1).await;
    drop(client);
    sleep(Duration::from_millis(1100)).await;

    let mut client = Client::connect(&server.address).await;
    let result = client
        .result("subscribe", recovery("short:1", 0, &epoch))
        .await;
    assert_eq!(result["recovered"], Value::Null, "{result}");
    assert_eq!((&result["offset"], &result["epoch"]), (&json!(1), &epoch));
    // This one has missed nothing.
    let mut client = Client::connect(&server.address).await;
    let result = client
        .result("subscribe", recovery("short:1", 1, &epoch))
        .await;
    assert_eq!(result["recovered"], true, "{result}");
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
            let mut client = Client::connect(&server.address).await;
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
    let mut client = Client::connect(&server.address).await;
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
