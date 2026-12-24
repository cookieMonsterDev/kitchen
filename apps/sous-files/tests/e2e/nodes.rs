//! Several nodes that share one database file.

use std::{collections::BTreeSet, time::Duration};

use futures_util::future::join_all;

use crate::support::{
    COMPLETION_EVENTS, Database, Reply, Server, ServerConfig, WebhookReceiver, send_file, text,
    upload_request,
};

const FILE: &[u8] = b"hello";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finish_an_upload_that_another_node_created() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let first = Server::start(&database, &receiver).await;
    let second = Server::start(&database, &receiver).await;

    let upload = upload_request(FILE);
    let created = first
        .client()
        .create("request-1", &upload)
        .await
        .expect(201);
    let repeated = second.client().create("request-1", &upload).await;
    assert_eq!(repeated.expect(200), created);
    first.stop();

    let client = second.client();
    let id = text(&created["id"]);
    assert_eq!(client.read(id).await.expect(200)["status"], "pending");
    assert!(send_file(&created["request"], FILE).await.is_success());
    client.check(id).await.expect(202);
    let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    assert_eq!(read["status"], "completed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn share_deliveries_without_repeating_any() {
    const UPLOADS: usize = 50;
    let database = Database::new();
    // Each node has a receiver of its own, which shows what the node delivers. They answer
    // so slowly, and a node sends so few events at once, that one alone falls behind.
    let receivers = [
        WebhookReceiver::start().await,
        WebhookReceiver::start().await,
    ];
    let mut nodes = Vec::new();
    for receiver in &receivers {
        receiver.reply_with(Reply::accept_after(Duration::from_secs(1)));
        let config = ServerConfig::new(&database, receiver).set("MAX_CONCURRENT_DELIVERIES", 32);
        nodes.push(config.start().await);
    }

    let clients = nodes.iter().map(Server::client).collect::<Vec<_>>();
    let ids = join_all((0..UPLOADS).map(async |number| {
        let client = &clients[number % clients.len()];
        client.upload(&upload_request(FILE), FILE).await
    }))
    .await;
    join_all(ids.iter().map(async |id| {
        let read = clients[0]
            .wait_until_delivered(id, &COMPLETION_EVENTS)
            .await;
        assert_eq!(read["status"], "completed");
    }))
    .await;
    drop(nodes);

    let deliveries = receivers.each_ref().map(WebhookReceiver::received);
    for deliveries in &deliveries {
        assert!(!deliveries.is_empty(), "one node did all the work");
    }
    let deliveries = deliveries.concat();
    let event_ids: BTreeSet<_> = deliveries
        .iter()
        .map(|delivery| &delivery.event_id)
        .collect();
    assert_eq!(event_ids.len(), COMPLETION_EVENTS.len() * UPLOADS);
    assert_eq!(deliveries.len(), event_ids.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn take_over_a_delivery_from_a_node_that_stops() {
    let database = Database::new();
    let stuck_receiver = WebhookReceiver::start().await;
    stuck_receiver.reply_with(Reply::accept_after(Duration::from_secs(60)));
    let first = ServerConfig::new(&database, &stuck_receiver)
        .set("SHUTDOWN_TIMEOUT_SECONDS", 1)
        .start()
        .await;
    let id = first.client().upload(&upload_request(FILE), FILE).await;
    let unanswered = stuck_receiver.first_try(&id, "upload.completed").await;
    stuck_receiver.first_try(&id, "file.ready").await;

    let receiver = WebhookReceiver::start().await;
    let second = Server::start(&database, &receiver).await;
    first.stop();
    let delivery = receiver.first_try(&id, "upload.completed").await;
    assert_eq!(delivery.event_id, unanswered.event_id);
    assert_eq!(delivery.body, unanswered.body);
    second
        .client()
        .wait_until_delivered(&id, &COMPLETION_EVENTS)
        .await;
}
