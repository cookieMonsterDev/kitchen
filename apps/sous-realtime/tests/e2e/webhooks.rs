//! What the backend learns without asking.

use std::{sync::Arc, time::Duration};

use axum::http::StatusCode;
use serde_json::json;
use tokio::{sync::Notify, time::sleep};

use crate::support::{Client, WebhookBackend, failure, seconds_from_now, token, wait_at_most};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_learns_which_channels_and_users_are_there() {
    let backend = WebhookBackend::default();
    let server = backend.start().await.start().await;
    let mut devices = Vec::new();
    for _ in 0..3 {
        let mut client = Client::connect_as(server.address(), "robot").await;
        client.subscribe("room").await;
        client.subscribe("quiet:1").await;
        devices.push(client);
    }
    let claims = json!({ "sub": "ghost", "hidden": true });
    let connect = json!({ "token": token(&claims) });
    let (ghost, _) = Client::connect_with(server.address(), connect).await;
    let online = &["user.online"][..];
    let occupied = &["channel.occupied"][..];
    let everybody = [("robot", online), ("ghost", online), ("room", occupied)];
    backend.learns(&everybody).await;

    // A moment without anybody is no news.
    let room = json!({ "channel": "room" });
    for client in &mut devices {
        client.result("unsubscribe", room.clone()).await;
    }
    sleep(Duration::from_secs(1)).await;
    devices[0].subscribe("room").await;
    devices.truncate(1);
    sleep(Duration::from_secs(3)).await;
    backend.learns(&everybody).await;

    drop((devices, ghost));
    let both = &["user.online", "user.offline"][..];
    backend
        .learns(&[
            ("robot", both),
            ("ghost", both),
            ("room", &["channel.occupied", "channel.empty"]),
        ])
        .await;
    let events = backend.events.lock().unwrap();
    let offline = events
        .iter()
        .filter(|event| event["type"] == "user.offline");
    for event in offline {
        let last_active = event["data"]["last_active"].as_i64().unwrap();
        assert!((seconds_from_now(-20)..=seconds_from_now(0)).contains(&last_active));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_backend_did_not_take_is_sent_again() {
    let backend = WebhookBackend::default();
    let failures = [
        failure(StatusCode::FOUND, 0),
        failure(StatusCode::BAD_REQUEST, 0),
        failure(StatusCode::SERVICE_UNAVAILABLE, 0),
    ];
    backend.failures.lock().unwrap().extend(failures);
    let server = backend.start().await.start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("room").await;
    backend.learns(&[("room", &["channel.occupied"])]).await;
    assert!(backend.failures.lock().unwrap().is_empty());

    // The backend may know that it is empty, although it has not said so.
    let failure = failure(StatusCode::INTERNAL_SERVER_ERROR, 0);
    backend.failures.lock().unwrap().push(failure);
    client
        .result("unsubscribe", json!({ "channel": "room" }))
        .await;
    backend.has_failed().await;
    client.subscribe("room").await;
    backend
        .learns(&[("room", &["channel.occupied", "channel.occupied"])])
        .await;
    let events = backend.events.lock().unwrap();
    let times: Vec<_> = events
        .iter()
        .map(|event| event["timestamp"].as_str().unwrap())
        .collect();
    assert!(times.is_sorted(), "{times:?}");
}

/// Also when the server already waits because of the answer to another request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backend_can_ask_for_more_time() {
    let backend = WebhookBackend::default();
    let signal = Arc::new(Notify::new());
    let mut slow = failure(StatusCode::TOO_MANY_REQUESTS, 5);
    slow.signal = Some(Arc::clone(&signal));
    backend.failures.lock().unwrap().push(slow);
    // Other nodes do not know about it.
    let server = backend.start().await.on_one_node().start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("room").await;
    backend.has_failed().await;
    let quick = failure(StatusCode::TOO_MANY_REQUESTS, 2);
    backend.failures.lock().unwrap().push(quick);
    client.subscribe("other").await;
    backend.has_failed().await;
    // The one that looks for events begins to wait for the two seconds.
    sleep(Duration::from_secs(1)).await;
    signal.notify_one();
    // What happens now has to wait too.
    client.subscribe("new").await;
    // Without the header, everything would be sent again after at most 1.5 seconds.
    sleep(Duration::from_secs(4)).await;
    assert!(backend.types().is_empty());
    let occupied = &["channel.occupied"][..];
    backend
        .learns(&[("room", occupied), ("other", occupied), ("new", occupied)])
        .await;
}

/// Only one of the four looks for events at a time, but not for as long as it sends some.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_do_not_wait_for_three_earlier_requests() {
    const REQUESTS: usize = 4;
    let backend = WebhookBackend::default();
    let signal = Arc::new(Notify::new());
    let failures = (0..REQUESTS).map(|_| {
        let mut slow = failure(StatusCode::SERVICE_UNAVAILABLE, 0);
        slow.signal = Some(Arc::clone(&signal));
        slow
    });
    backend.failures.lock().unwrap().extend(failures);
    let server = backend.start().await.on_one_node().start().await;
    let mut client = Client::connect(server.address()).await;
    let rooms: Vec<_> = (0..REQUESTS)
        .map(|number| format!("room{number}"))
        .collect();
    for (number, room) in rooms.iter().enumerate() {
        client.subscribe(room).await;
        let is_sent = async || backend.failures.lock().unwrap().len() == REQUESTS - number - 1;
        // After 15 seconds the server gives up a request, and could then send the next one.
        wait_at_most(Duration::from_secs(10), "sent", is_sent).await;
    }
    assert!(backend.types().is_empty());
    signal.notify_waiters();
    let occupied = &["channel.occupied"][..];
    let expected: Vec<_> = rooms.iter().map(|room| (&**room, occupied)).collect();
    backend.learns(&expected).await;
}

/// Nobody else knows later that they are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_node_says_everything_before_it_stops() {
    let backend = WebhookBackend::default();
    let config = backend.start().await.in_memory();
    let namespaces = "[default]\nsubscribe = \"everyone\"\nwebhooks = true\nempty_delay = \"1h\"";
    let config = config.set("NAMESPACES", namespaces);
    let server = config.set("STATUS_OFFLINE_DELAY_SECONDS", 3600);
    let server = server.start().await;
    let mut client = Client::connect_as(server.address(), "robot").await;
    client.subscribe("room").await;
    let (online, occupied) = (&["user.online"][..], &["channel.occupied"][..]);
    backend
        .learns(&[("robot", online), ("room", occupied)])
        .await;

    let stopped = tokio::task::spawn_blocking(move || server.stop());
    client.closed().await;
    stopped.await.unwrap();
    let user = &["user.online", "user.offline"][..];
    let channel = &["channel.occupied", "channel.empty"][..];
    backend.learns(&[("robot", user), ("room", channel)]).await;
}
