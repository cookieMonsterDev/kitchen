use std::sync::atomic::Ordering;

use axum::{Router, http::StatusCode};
use kitchen_telemetry::testing::{Collector, Logs};
use kitchen_webhooks::SigningKeys;
use sqlx::Executor;
use tokio::{sync::watch, time::timeout};

use super::*;
use crate::{
    checks,
    config::{UploadSettings, WebhookConfig},
    model::{EventType, NewEvent, new_id},
    storage::{Buckets, testing::MemoryBucket},
    store::testing::{CheckReason, TestDatabase},
    telemetry::{APP, Telemetry, Work},
    testing::{LEASE, NO_LIMITS, file, lease_keeper, new_upload, serve, upload_settings},
    webhooks,
    worker::Shutdown,
};

const PATIENCE: Duration = Duration::from_secs(20);

struct Node {
    store: Store,
    metrics: QueueMetrics,
    collector: Collector,
    telemetry: Telemetry,
    shutdown: Shutdown,
    database: TestDatabase,
}

impl Node {
    async fn new(buckets: &[&str]) -> Self {
        let database = TestDatabase::new();
        let store = database.open().await;
        let collector = Collector::start().await;
        let telemetry = Telemetry::new(collector.telemetry(&APP));
        let buckets: Vec<_> = buckets.iter().map(|&bucket| bucket.to_owned()).collect();
        let metrics = telemetry.queue_metrics(&store, buckets.iter(), DeliveryScope::All);
        Self {
            store,
            metrics: metrics.unwrap(),
            collector,
            telemetry,
            shutdown: Shutdown::default(),
            database,
        }
    }

    async fn create_events(&self, key: &str, count: usize) {
        create_upload(&self.store, key).await;
        let checks = self
            .store
            .take_checks_for(CheckReason::Schedule, "photos", 1, LEASE);
        let lease = &checks.await.unwrap()[0].lease;
        let new_event = || NewEvent {
            id: new_id("evt"),
            kind: EventType::UploadCompleted,
            payload: "{}".to_owned(),
        };
        let events = std::iter::repeat_with(new_event).take(count).collect();
        let file = file();
        let completed = self.store.complete_upload(lease, &file, vec![], events);
        assert!(completed.await.unwrap());
    }

    /// Waits until the state of the queue and the number of pending events are as expected.
    async fn wait_for(&self, queue: &'static str, is_expected: impl Fn(QueueState, u64) -> bool) {
        let name = KeyValue::new("queue", queue);
        let mut last = None;
        let waiting = async {
            loop {
                let reading = self.metrics.read().await.unwrap();
                let mut queues = reading.queues.iter();
                let (_, state) = queues.find(|(names, _)| names.contains(&name)).unwrap();
                last = Some((*state, reading.pending_events));
                if is_expected(*state, reading.pending_events) {
                    return;
                }
                sleep(Duration::from_millis(20)).await;
            }
        };
        let is_reached = timeout(PATIENCE, waiting).await.is_ok();
        assert!(is_reached, "{queue} stays at {last:?}");
    }
}

async fn create_upload(store: &Store, key: &str) {
    let upload = new_upload(key);
    store.create_upload(upload, NO_LIMITS).await.unwrap();
}

#[tokio::test]
async fn checks_wait_while_a_bucket_hangs_but_not_when_it_refuses() {
    let node = Node::new(&["photos"]).await;
    let uploads = checks::CONCURRENCY + 3;
    for number in 0..uploads {
        create_upload(&node.store, &format!("{number}.png")).await;
    }
    let files = MemoryBucket::default();
    files.hangs.store(true, Ordering::Relaxed);
    let bucket = Arc::new(files.start().await);
    tokio::spawn(checks::run(
        lease_keeper(&node.store, &node.shutdown),
        Arc::new(Buckets::from([("photos".to_owned(), bucket)])),
        Arc::default(),
        UploadSettings {
            scheduled_checks_per_second: 1000.try_into().unwrap(),
            ..upload_settings()
        },
        Telemetry::default(),
        node.shutdown.clone(),
    ));
    let is_growing_old =
        |state: QueueState, _| state.size == 3 && state.oldest_age >= Duration::from_secs(2);
    node.wait_for("checks", is_growing_old).await;

    files.fails.store(true, Ordering::Relaxed);
    files.hangs.store(false, Ordering::Relaxed);
    node.wait_for("checks", |state, _| state.size == 0).await;
    let unfinished = node.store.unfinished_uploads().await.unwrap();
    assert_eq!(unfinished, [("photos".to_owned(), uploads as i64)]);
}

#[tokio::test]
async fn events_pile_up_until_the_endpoint_works_again() {
    let node = Node::new(&["photos"]).await;
    // Without an answer, it hangs.
    let (answer, answers) = watch::channel(None);
    let respond = move || {
        let mut answers = answers.clone();
        async move {
            let answer = *answers.wait_for(Option::is_some).await.unwrap();
            answer.unwrap()
        }
    };
    let endpoint = serve(Router::new().fallback(respond)).await;
    let webhook = WebhookConfig {
        name: None,
        scope: DeliveryScope::All,
        url: endpoint.parse().unwrap(),
        keys: SigningKeys::parse("whsec_AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=").unwrap(),
        max_concurrent_deliveries: 1,
    };
    tokio::spawn(webhooks::run(
        lease_keeper(&node.store, &node.shutdown),
        vec![webhook],
        reqwest::Client::new(),
        Telemetry::default(),
        node.shutdown.clone(),
    ));
    let is = |size, pending| {
        move |state: QueueState, pending_events| (state.size, pending_events) == (size, pending)
    };
    node.wait_for("deliveries", is(0, 0)).await;
    node.create_events("a.png", 3).await;
    node.wait_for("deliveries", is(2, 3)).await;
    node.create_events("b.png", 2).await;
    node.wait_for("deliveries", is(4, 5)).await;

    answer.send_replace(Some(StatusCode::INTERNAL_SERVER_ERROR));
    node.wait_for("deliveries", is(0, 5)).await;
    node.create_events("c.png", 1).await;
    node.wait_for("deliveries", is(0, 6)).await;

    answer.send_replace(Some(StatusCode::NO_CONTENT));
    node.wait_for("deliveries", is(0, 0)).await;
}

#[tokio::test]
async fn exports_every_queue_of_the_configuration() {
    let mut node = Node::new(&["photos", "videos"]).await;
    create_upload(&node.store, "a.png").await;
    node.metrics.update().await;
    node.telemetry.shutdown().await;

    let exported = node.collector.metrics();
    let expected = [
        ("sous_files.event.pending", "{event}", vec!["0"]),
        (
            "sous_files.queue.size",
            "{item}",
            vec![
                "bucket=photos class=image queue=jobs 0",
                "bucket=photos class=video queue=jobs 0",
                "bucket=photos queue=checks 1",
                "bucket=photos queue=deletions 0",
                "bucket=videos class=image queue=jobs 0",
                "bucket=videos class=video queue=jobs 0",
                "bucket=videos queue=checks 0",
                "bucket=videos queue=deletions 0",
                "queue=deliveries 0",
            ],
        ),
    ];
    for (name, unit, series) in expected {
        let metric = &exported[name];
        assert_eq!((&*metric.unit, metric.kind), (unit, "gauge"), "{name}");
        assert!(metric.series.iter().eq(&series), "{:?}", metric.series);
    }
    let ages = &exported["sous_files.queue.oldest.age"];
    assert_eq!(
        (&*ages.unit, ages.kind, ages.series.len()),
        ("s", "gauge", 9)
    );
}

#[tokio::test]
async fn exports_no_old_numbers_when_the_database_fails() {
    let mut node = Node::new(&["photos"]).await;
    let mut connection = node.database.connect().await;
    let (logs, _guards) = Logs::collect();
    for _ in 0..2 {
        node.metrics.update().await;
        assert!(node.metrics.last.lock().is_some());
        assert!(logs.lines().is_empty());

        let hide = "ALTER TABLE events RENAME TO hidden";
        connection.execute(hide).await.unwrap();
        for _ in 0..3 {
            node.metrics.update().await;
        }
        let lines = logs.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("cannot measure the waiting work"));
        let restore = "ALTER TABLE hidden RENAME TO events";
        connection.execute(restore).await.unwrap();
    }

    // Without another metric, nothing at all would be exported.
    let check = async { Ok("completed") };
    let telemetry = node.telemetry.clone();
    telemetry.record_work(Work::Check, None, check).await;
    node.telemetry.shutdown().await;
    let exported: Vec<_> = node.collector.metrics().into_keys().collect();
    assert_eq!(exported, ["sous_files.check.duration"]);
}

#[tokio::test]
async fn measures_nothing_when_metrics_are_not_exported() {
    let store = TestDatabase::new().open().await;
    let collector = Collector::start().await;
    let without_metrics = Telemetry::new(collector.telemetry_without_metrics(&APP));
    for telemetry in [Telemetry::default(), without_metrics] {
        let buckets = ["photos".to_owned()];
        let metrics = telemetry.queue_metrics(&store, buckets.iter(), DeliveryScope::All);
        assert!(metrics.is_none());
    }
}

#[tokio::test]
async fn reads_again_and_again_until_the_shutdown() {
    let node = Node::new(&["photos"]).await;
    let last = node.metrics.last.clone();
    let has_read = async |size| {
        let is_read = || {
            let last = last.lock();
            last.as_ref()
                .is_some_and(|last| last.queues[0].1.size == size)
        };
        while !is_read() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    let running = tokio::spawn(node.metrics.run(node.shutdown.stop.clone()));
    timeout(PATIENCE, has_read(0)).await.unwrap();

    create_upload(&node.store, "a.png").await;
    tokio::time::pause();
    tokio::time::advance(READ_INTERVAL).await;
    tokio::time::resume();
    timeout(PATIENCE, has_read(1)).await.unwrap();

    node.shutdown.stop.cancel();
    timeout(PATIENCE, running).await.unwrap().unwrap();
    assert!(last.lock().is_none());
}
