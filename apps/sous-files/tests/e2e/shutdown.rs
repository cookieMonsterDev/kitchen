//! `SIGTERM` while events are being delivered.

use std::time::Duration;

use crate::support::{
    COMPLETION_EVENTS, Database, Reply, Server, ServerConfig, WebhookReceiver, upload_request,
};

const FILE: &[u8] = b"hello";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finishes_a_delivery_before_it_stops() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    receiver.reply_with(Reply::accept_after(Duration::from_secs(1)));
    let id = server.client().upload(&upload_request(FILE), FILE).await;
    for event_type in COMPLETION_EVENTS {
        receiver.first_try(&id, event_type).await;
    }
    server.stop();

    let server = Server::start(&database, &receiver).await;
    server
        .client()
        .wait_until_delivered(&id, &COMPLETION_EVENTS)
        .await;
    server.stop();
    assert_eq!(receiver.received().len(), COMPLETION_EVENTS.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn leaves_an_unfinished_delivery_to_the_next_start() {
    let database = Database::new();
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
    /// For returning the work and ending the process, or the container.
    const TOLERANCE: Duration = Duration::from_secs(3);
    let receiver = WebhookReceiver::start().await;
    receiver.reply_with(Reply::accept_after(Duration::from_secs(60)));
    let config = ServerConfig::new(&database, &receiver)
        .set("SHUTDOWN_TIMEOUT_SECONDS", SHUTDOWN_TIMEOUT.as_secs());
    let server = config.clone().start().await;
    let id = server.client().upload(&upload_request(FILE), FILE).await;
    for event_type in COMPLETION_EVENTS {
        receiver.first_try(&id, event_type).await;
    }
    let duration = server.stop();
    assert!(duration < SHUTDOWN_TIMEOUT + TOLERANCE, "{duration:?}");

    receiver.reply_with(Reply::accept());
    let server = config.start().await;
    for event_type in COMPLETION_EVENTS {
        let tries = receiver.tries(&id, event_type, 2).await;
        assert_eq!(tries[0].event_id, tries[1].event_id);
        assert_eq!(tries[0].body, tries[1].body);
    }
    server
        .client()
        .wait_until_delivered(&id, &COMPLETION_EVENTS)
        .await;
}
