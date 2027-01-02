//! Nodes that end or stand still in the middle of their work.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use futures_util::{StreamExt, stream};
use serde_json::json;

use crate::{
    sim::behaviour::{Behaviour, Service},
    support::{
        ANN, Api, Database, Providers, Server, ServerConfig, Signal, WebhookReceiver, eventually,
        ipad, list, message_to, only_delivery, steps, text,
    },
};

const LEASE_SECONDS: u64 = 5;

/// After this time, the work of a node that is gone belongs to others.
const TAKEOVER: Duration = Duration::from_secs(LEASE_SECONDS + 5);

const BATCHES: usize = 100;
const MESSAGES_IN_BATCH: usize = 50;

/// Sends batches to the nodes in turn, and each again to the next node until one accepted it. Gives
/// the IDs of all messages.
async fn send_batches(nodes: &[Api], sent: &AtomicUsize) -> Vec<String> {
    let batch = json!({ "messages": vec![message_to(ANN); MESSAGES_IN_BATCH] }).to_string();
    let accepted = stream::iter(0..BATCHES).map(async |number| {
        let key = format!("batch-{number}");
        let turn = AtomicUsize::new(number);
        let ids = eventually("an accepted batch", async || {
            let api = &nodes[turn.fetch_add(1, Ordering::Relaxed) % nodes.len()];
            let headers = [("idempotency-key", key.as_str())];
            let path = "/v1/apps/shop/messages/batch";
            let method = reqwest::Method::POST;
            let answer = api
                .try_call(method, path, &headers, Some(batch.clone()))
                .await;
            let answer = answer.ok().filter(|answer| answer.status < 300)?;
            let messages = list(&answer.body["messages"]).iter();
            Some(
                messages
                    .map(|message| text(&message["id"]).to_owned())
                    .collect::<Vec<_>>(),
            )
        })
        .await;
        sent.fetch_add(1, Ordering::Relaxed);
        ids
    });
    let accepted: Vec<_> = accepted.buffer_unordered(8).collect().await;
    accepted.concat()
}

/// Some messages whose end is stored, so that no node may send them again.
async fn ended(api: &Api) -> Vec<String> {
    eventually("messages that have ended", async || {
        let path = "/v1/apps/shop/messages?status=accepted&limit=100";
        let answer = api.get(path).await.expect(200);
        let messages = list(&answer["messages"]).iter();
        let ids: Vec<_> = messages
            .map(|message| text(&message["id"]).to_owned())
            .collect();
        (ids.len() == 100).then_some(ids)
    })
    .await
}

/// Checks that each message arrived, and that these arrived once.
async fn check(api: &Api, providers: &Providers, ids: &[String], once: &[String]) {
    assert_eq!(ids.len(), BATCHES * MESSAGES_IN_BATCH);
    let mut taken_over = 0;
    for id in ids {
        let message = api.finished_within(Duration::from_secs(60), id).await;
        assert_eq!(message["status"], "accepted", "{message}");
        let steps = [steps(&message), steps(&only_delivery(&message))].concat();
        taken_over += usize::from(steps.contains(&"waiting node_stopped".to_owned()));
    }
    let repeats = providers.repeats();
    let accepted = providers.accepted(Service::Apns);
    println!(
        "{} pushes, {repeats} repeats, {taken_over} messages taken over",
        accepted.len()
    );
    assert!(
        repeats <= 8_192,
        "repeats exceeded documented per-node crash limit: {repeats}"
    );
    assert_eq!(
        accepted.len() as u64 - repeats,
        ids.len() as u64,
        "nothing is lost"
    );
    let mut collapse_ids: HashMap<&str, Option<&str>> = HashMap::new();
    for push in &accepted {
        let Some(message_id) = push.message_id.as_deref() else {
            continue;
        };
        let cid = push.header("apns-collapse-id");
        assert!(cid.is_some_and(|v| !v.is_empty()), "missing collapse id");
        if let Some(prev) = collapse_ids.insert(message_id, cid) {
            assert_eq!(prev, cid, "repeat of {message_id} changed apns-collapse-id");
        }
    }
    for id in once {
        assert_eq!(providers.accepted_of(id).len(), 1, "{id} arrived again");
    }
}

async fn config(database: &Database) -> (Providers, WebhookReceiver, ServerConfig) {
    let providers = Providers::start().await;
    providers.behave(Behaviour {
        delay_ms: 20..=80,
        ..Behaviour::default()
    });
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(database, &providers, &receiver);
    (
        providers,
        receiver,
        config.set("LEASE_SECONDS", LEASE_SECONDS),
    )
}

async fn until_half_is_sent(sent: &AtomicUsize) {
    eventually("half of the batches", async || {
        (sent.load(Ordering::Relaxed) >= BATCHES / 2).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_is_killed_continues_after_its_restart() {
    let database = Database::new();
    let (providers, _receiver, config) = config(&database).await;
    let server = config.clone().start().await;
    server.api().register(ANN, "phone", &ipad(1)).await;

    let batch = json!({ "messages": vec![message_to(ANN); MESSAGES_IN_BATCH] });
    let mut ids = Vec::new();
    let mut once = Vec::new();
    let mut node = Some(server);
    for number in 0..BATCHES {
        if number == BATCHES / 2 {
            let killed = node.take().unwrap();
            once = ended(&killed.api()).await;
            killed.kill();
            node = Some(config.clone().start().await);
        }
        let api = node.as_ref().unwrap().api();
        let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
        let accepted = accepted.expect(202);
        let messages = list(&accepted["messages"]).iter();
        ids.extend(messages.map(|message| text(&message["id"]).to_owned()));
    }

    check(&node.unwrap().api(), &providers, &ids, &once).await;
}

/// `scripts/test-e2e.sh` skips these without `--postgres`, because a file has only one node.
mod with_postgres {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs compose.test.yaml"]
    async fn another_node_takes_over_the_work_of_a_killed_one() {
        let database = Database::new();
        assert!(database.is_postgres(), "two nodes need PostgreSQL");
        let (providers, _receiver, config) = config(&database).await;
        let (first, second) = tokio::join!(config.clone().start(), config.start());
        let nodes = [first.api(), second.api()];
        nodes[0].register(ANN, "phone", &ipad(1)).await;

        let sent = AtomicUsize::new(0);
        let kill = async {
            until_half_is_sent(&sent).await;
            let once = ended(&nodes[0]).await;
            first.kill();
            once
        };
        let (ids, once) = tokio::join!(send_batches(&nodes, &sent), kill);

        check(&nodes[1], &providers, &ids, &once).await;
    }

    /// As a virtual machine does that moves to another host. The node must notice that its work is
    /// not its own any more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs compose.test.yaml"]
    async fn a_node_that_stands_still_gives_up_its_work() {
        let database = Database::new();
        assert!(database.is_postgres(), "two nodes need PostgreSQL");
        let (providers, _receiver, config) = config(&database).await;
        let (first, second) = tokio::join!(config.clone().start(), config.start());
        let nodes = [first.api(), second.api()];
        nodes[0].register(ANN, "phone", &ipad(1)).await;

        let sent = AtomicUsize::new(0);
        let pause = async {
            until_half_is_sent(&sent).await;
            let once = ended(&nodes[0]).await;
            first.signal(Signal::Pause);
            tokio::time::sleep(TAKEOVER + Duration::from_secs(3)).await;
            first.signal(Signal::Continue);
            once
        };
        // A request to the node that stands still ends only when this gives up, so ask the other one.
        let (ids, once) = tokio::join!(send_batches(&nodes[1..], &sent), pause);
        check(&nodes[1], &providers, &ids, &once).await;

        eventually("a node that works again", async || {
            let status = first.status("/health/ready").await;
            (status == Some(200)).then_some(())
        })
        .await;
        let id = nodes[0].send(&message_to(ANN)).await;
        assert_eq!(nodes[0].finished(&id).await["status"], "accepted");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs compose.test.yaml"]
    async fn nodes_share_a_database_without_repeating_anything() {
        let database = Database::new();
        assert!(database.is_postgres(), "two nodes need PostgreSQL");
        let (providers, _receiver, config) = config(&database).await;
        let (first, second) = tokio::join!(config.clone().start(), config.start());
        let nodes: Vec<_> = [&first, &second].map(Server::api).into();
        nodes[0].register(ANN, "phone", &ipad(1)).await;

        let ids = send_batches(&nodes, &AtomicUsize::new(0)).await;
        check(&nodes[0], &providers, &ids, &ids).await;
        // Both see the same messages, and a key of one is known to the other.
        let sent = nodes[0].send_with_key("order-1", &message_to(ANN)).await;
        let sent = sent.expect(202);
        let repeated = nodes[1].send_with_key("order-1", &message_to(ANN)).await;
        assert_eq!(repeated.expect(200), sent);
        let id = text(&sent["id"]);
        assert_eq!(nodes[1].finished(id).await["id"], id);
    }
}
