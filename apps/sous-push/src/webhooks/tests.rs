//! Batches from a table in memory to a local receiver.

use std::{collections::BTreeSet, time::Duration};

use axum::{
    Router,
    extract::State,
    http::{
        HeaderMap, StatusCode, Uri,
        header::{LOCATION, RETRY_AFTER},
    },
    response::{IntoResponse, Response},
};
use jiff::Timestamp;
use kitchen_telemetry::testing::{Collector, Logs, serve, traceparent_of, url_of};
use kitchen_webhooks::SigningKeys;
use reqwest::Url;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout},
};

use super::{
    testing::{BODY, MemoryQueue, RowState, event_batch},
    *,
};
use crate::{
    model::now,
    outage::OutageLog,
    telemetry::{Telemetry, testing::APP},
};

const PATIENCE: Duration = Duration::from_secs(10);

/// The current one, and one for receivers that have not switched yet.
const SECRETS: &str = "whsec_AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE= \
                       whsec_AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";

#[tokio::test]
async fn sends_a_batch_with_a_signature_that_can_be_verified() {
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    let batch = event_batch(Lane::Direct);
    node.hand_over(&batch);

    let request = receiver.next_request().await;
    let id = batch.id.to_string();
    assert_eq!(request.body, BODY);
    assert_eq!(request.header("webhook-id"), id);
    assert_eq!(request.header("content-type"), "application/json");
    let user_agent = concat!("sous-push/", env!("CARGO_PKG_VERSION"));
    assert_eq!(request.header("user-agent"), user_agent);
    assert!(!request.headers.contains_key("traceparent"));
    let timestamp: i64 = request.header("webhook-timestamp").parse().unwrap();
    assert!((Timestamp::now().as_second() - timestamp).abs() < 60);
    let signature = keys().sign(&id, timestamp, BODY.as_bytes());
    assert_eq!(signature.split(' ').count(), 2);
    assert_eq!(request.header("webhook-signature"), signature);

    request.answer(StatusCode::NO_CONTENT);
    let queue = node.stop().await;
    assert_eq!(queue.state(batch.id), RowState::Ended(EventsEnd::Delivered));
}

#[tokio::test]
async fn tries_again_with_the_same_id_and_bytes() {
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    let batch = event_batch(Lane::Direct);
    node.hand_over(&batch);
    let first = receiver.next_request().await;
    let id = first.header("webhook-id").to_owned();
    first.answer((StatusCode::INTERNAL_SERVER_ERROR, "a private detail"));
    let queue = node.stop().await;
    let (wait, error) = wait_of(&queue, &batch);
    assert_eq!(error, "status 500");
    assert!((4_000..6_000).contains(&wait), "{wait}");

    queue.make_due(batch.id, 1);
    let node = Node::on(queue, vec![config("main", &receiver.url)]);
    let second = receiver.next_request().await;
    assert_eq!(second.header("webhook-id"), id);
    assert_eq!(second.body, BODY);
    second.answer(StatusCode::OK);
    let (row, state) = node.stop().await.row(batch.id);
    assert_eq!(state, RowState::Ended(EventsEnd::Delivered));
    assert_eq!(row.tries, 2);
}

#[tokio::test]
async fn waits_as_long_as_a_busy_receiver_asks() {
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    let answers = [
        (StatusCode::TOO_MANY_REQUESTS, 3_600_000),
        (StatusCode::SERVICE_UNAVAILABLE, 3_600_000),
        (StatusCode::BAD_GATEWAY, 6_000),
    ];
    let mut batches = Vec::new();
    for (status, _) in answers {
        let batch = event_batch(Lane::Direct);
        node.hand_over(&batch);
        let request = receiver.next_request().await;
        request.answer((status, [(RETRY_AFTER, "3600")]));
        batches.push(batch);
    }
    let queue = node.stop().await;
    for ((status, expected), batch) in answers.iter().zip(&batches) {
        let (wait, _) = wait_of(&queue, batch);
        let expected = expected - 5_000..=*expected;
        assert!(expected.contains(&wait), "{status}: {wait}");
    }
}

#[tokio::test]
async fn gives_up_after_the_last_try() {
    let (logs, _guards) = Logs::collect();
    let mut receiver = Receiver::start().await;
    let batch = event_batch(Lane::Direct);
    let queue = Arc::new(MemoryQueue::default());
    queue.add_due(&batch);
    queue.make_due(batch.id, 23);
    let node = Node::on(queue, vec![config("main", &receiver.url)]);
    receiver
        .next_request()
        .await
        .answer(StatusCode::BAD_GATEWAY);
    let (row, state) = node.stop().await.row(batch.id);
    let error = "status 502".into();
    assert_eq!(state, RowState::Ended(EventsEnd::Failed { error }));
    assert_eq!(row.tries, 24);
    let lines = logs.lines();
    let id = batch.id.to_string();
    let is_told = |line: &String| line.contains("ERROR") && line.contains(&id);
    assert!(lines.iter().any(is_told), "{lines:?}");
}

#[tokio::test]
async fn a_redirect_is_a_failed_try() {
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    let batch = event_batch(Lane::Direct);
    node.hand_over(&batch);
    let request = receiver.next_request().await;
    request.answer((StatusCode::TEMPORARY_REDIRECT, [(LOCATION, "/elsewhere")]));
    let queue = node.stop().await;
    assert_eq!(wait_of(&queue, &batch).1, "status 307");
    assert!(receiver.requests.try_recv().is_err(), "a second request");
}

#[tokio::test]
async fn says_why_there_was_no_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed: Url = url_of(&listener).parse().unwrap();
    drop(listener);
    let mut receiver = Receiver::start().await;
    let webhooks = vec![config("closed", &closed), config("main", &receiver.url)];
    let node = Node::start(webhooks);
    let refused = EventBatch {
        webhook: "closed".into(),
        ..event_batch(Lane::Direct)
    };
    let interrupted = event_batch(Lane::Direct);
    node.hand_over(&refused);
    node.hand_over(&interrupted);
    // The receiver closes the connection of a request that gets no answer.
    drop(receiver.next_request().await);
    let queue = node.stop().await;
    assert_eq!(wait_of(&queue, &refused).1, "cannot connect");
    assert_eq!(wait_of(&queue, &interrupted).1, "the connection failed");
}

#[tokio::test]
async fn waits_15_seconds_for_an_answer() {
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    let batch = event_batch(Lane::Direct);
    node.hand_over(&batch);
    let _unanswered = receiver.next_request().await;
    // Such a clock jumps to the next deadline as soon as there is nothing else to do.
    tokio::time::pause();
    let started_at = Instant::now();
    node.shutdown.stop.cancel();
    let queue = Arc::clone(&node.queue);
    node.task.await.unwrap();
    let waited = started_at.elapsed();
    assert!((14..=15).contains(&waited.as_secs()), "{waited:?}");
    assert_eq!(wait_of(&queue, &batch).1, "timeout");
}

#[tokio::test]
async fn a_receiver_that_does_not_answer_holds_back_no_other() {
    let [mut silent, mut other] = [Receiver::start().await, Receiver::start().await];
    let webhooks = vec![config("silent", &silent.url), config("main", &other.url)];
    let node = Node::start(webhooks);
    let large = |webhook: &str| EventBatch {
        webhook: webhook.into(),
        body: vec![b' '; payload::MAX_BYTES].into(),
        ..event_batch(Lane::Direct)
    };
    let for_silent: Vec<_> = (0..100).map(|_| large("silent")).collect();
    for batch in &for_silent {
        node.hand_over(batch);
    }
    let mut unanswered = Vec::new();
    for _ in 0..16 {
        unanswered.push(silent.next_request().await);
    }
    for _ in 0..50 {
        assert!(node.sender.has_room());
        let batch = large("main");
        node.hand_over(&batch);
        let request = other.next_request().await;
        assert_eq!(request.header("webhook-id"), batch.id.to_string());
        request.answer(StatusCode::OK);
    }
    // Its part of the memory is full, and the others wait in the table.
    assert!(silent.requests.try_recv().is_err());
    assert_eq!(node.queue.due(), 100 - 16);
    node.shutdown.abort.cancel();
    let queue = node.stop().await;
    let is_due = |batch: &EventBatch| queue.state(batch.id) == RowState::Due;
    assert!(for_silent.iter().all(is_due));
}

#[tokio::test]
async fn finishes_open_requests_at_the_stop() {
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    let batch = event_batch(Lane::Direct);
    node.hand_over(&batch);
    let request = receiver.next_request().await;
    let sender = node.sender.clone();
    let (queue, ()) = tokio::join!(node.stop(), async { request.answer(StatusCode::OK) });
    assert_eq!(queue.state(batch.id), RowState::Ended(EventsEnd::Delivered));
    assert!(!sender.has_room());
}

#[tokio::test]
async fn gives_an_open_request_back_at_the_abort() {
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    let batch = event_batch(Lane::Direct);
    node.hand_over(&batch);
    let _unanswered = receiver.next_request().await;
    node.shutdown.abort.cancel();
    let (row, state) = node.stop().await.row(batch.id);
    assert_eq!((row.tries, state), (0, RowState::Due));
}

#[tokio::test]
async fn runs_without_webhooks_until_the_stop() {
    let mut node = Node::start(Vec::new());
    let early = timeout(Duration::from_millis(50), &mut node.task).await;
    assert!(early.is_err());
    node.stop().await;
}

#[tokio::test]
async fn logs_an_outage_once_and_nothing_private() {
    let (logs, _guards) = Logs::collect();
    let mut receiver = Receiver::start().await;
    let node = Node::start(vec![config("main", &receiver.url)]);
    for _ in 0..5 {
        node.hand_over(&event_batch(Lane::Direct));
        let request = receiver.next_request().await;
        request.answer((StatusCode::BAD_GATEWAY, "a private detail"));
    }
    node.stop().await;
    let lines = logs.lines();
    let warnings = lines.iter().filter(|line| line.contains("WARN"));
    let warnings: Vec<_> = warnings.collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("the webhook main") && warnings[0].contains("status 502"));
    let host = receiver.url.authority();
    let private = [host, "/hooks", "été", "private detail", "whsec", "v1,"];
    for word in private {
        assert!(!lines.iter().any(|line| line.contains(word)), "{word}");
    }
}

#[tokio::test]
async fn exports_each_try_and_hands_on_its_trace() {
    let mut receiver = Receiver::start().await;
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    let _logs = telemetry.export_logs();
    let queue = Arc::new(MemoryQueue::default());
    let last = event_batch(Lane::Direct);
    queue.add_due(&last);
    queue.make_due(last.id, 23);
    let webhooks = vec![config("main", &receiver.url)];
    let node = Node::measured_by(queue, webhooks, telemetry.metrics());
    let mut traceparents = BTreeSet::new();
    let failed = receiver.next_request().await;
    traceparents.insert(failed.header("traceparent").to_owned());
    failed.answer(StatusCode::NOT_FOUND);
    for status in [StatusCode::OK, StatusCode::OK, StatusCode::NOT_FOUND] {
        node.hand_over(&event_batch(Lane::Direct));
        let request = receiver.next_request().await;
        traceparents.insert(request.header("traceparent").to_owned());
        request.answer(status);
    }
    node.stop().await;
    telemetry.shutdown().await;

    let spans = &collector.spans()["webhook"];
    let sent: BTreeSet<_> = spans.iter().map(traceparent_of).collect();
    assert_eq!(sent, traceparents);
    assert_eq!(sent.len(), 4);
    let metrics = collector.metrics();
    let series = |name: &str| metrics[name].series.iter().cloned().collect::<Vec<_>>();
    assert_eq!(
        series("sous_push.webhook.request.duration"),
        [
            "outcome=delivered webhook=main 2",
            "outcome=failed webhook=main 1",
            "outcome=later webhook=main 1",
        ]
    );
    assert_eq!(
        series("sous_push.webhook.events"),
        [
            "outcome=delivered webhook=main 6",
            "outcome=failed webhook=main 3",
            "outcome=later webhook=main 3",
        ]
    );
    assert_eq!(series("sous_push.memory.used"), ["buffer=events 0"]);
    let host = receiver.url.authority();
    let private = [host, "/hooks", "été", "whsec", "v1,"];
    collector.assert_nothing_private(&APP, &private);
}

/// How long the batch waits for its next try in milliseconds, and why.
#[track_caller]
fn wait_of(queue: &MemoryQueue, batch: &EventBatch) -> (Millis, String) {
    let state = queue.state(batch.id);
    let RowState::Ended(EventsEnd::Later { due_at, error }) = state else {
        panic!("{state:?}");
    };
    (due_at - now(), error.into())
}

fn keys() -> SigningKeys {
    SigningKeys::parse(SECRETS).unwrap()
}

fn config(name: &str, url: &Url) -> WebhookConfig {
    WebhookConfig {
        name: name.into(),
        url: url.clone(),
        keys: keys(),
        events: EventFilter::default(),
    }
}

/// The part of a node that sends webhooks.
struct Node {
    queue: Arc<MemoryQueue>,
    sender: EventSender,
    shutdown: Shutdown,
    task: JoinHandle<()>,
}

impl Node {
    fn start(webhooks: Vec<WebhookConfig>) -> Self {
        Self::on(Arc::default(), webhooks)
    }

    fn on(queue: Arc<MemoryQueue>, webhooks: Vec<WebhookConfig>) -> Self {
        Self::measured_by(queue, webhooks, Metrics::default())
    }

    fn measured_by(
        queue: Arc<MemoryQueue>,
        webhooks: Vec<WebhookConfig>,
        metrics: Metrics,
    ) -> Self {
        let client = kitchen_http::client().build().unwrap();
        let outages = Arc::new(OutageLog::new("the database"));
        let webhooks = Webhooks::new(Arc::clone(&queue) as _, webhooks, client, metrics, outages);
        let (sender, batches) = handoff();
        let shutdown = Shutdown::default();
        Self {
            queue,
            sender,
            task: tokio::spawn(webhooks.run(batches, shutdown.clone())),
            shutdown,
        }
    }

    fn hand_over(&self, batch: &EventBatch) {
        self.queue.add_held(batch);
        self.sender.send(vec![batch.clone()]);
    }

    async fn stop(self) -> Arc<MemoryQueue> {
        self.shutdown.stop.cancel();
        let stopped = timeout(PATIENCE, self.task).await;
        stopped.expect("it stops").unwrap();
        assert_eq!(self.sender.used(), 0);
        self.queue
    }
}

/// A webhook that leaves every answer to the test.
struct Receiver {
    url: Url,
    requests: mpsc::UnboundedReceiver<Request>,
}

struct Request {
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    answer: oneshot::Sender<Response>,
}

impl Receiver {
    async fn start() -> Self {
        let (sender, requests) = mpsc::unbounded_channel();
        let router = Router::new().fallback(receive).with_state(sender);
        let url = serve(router).await + "/hooks/secret";
        Self {
            url: url.parse().unwrap(),
            requests,
        }
    }

    async fn next_request(&mut self) -> Request {
        let request = timeout(PATIENCE, self.requests.recv()).await;
        let request = request.expect("a request arrives").unwrap();
        assert_eq!(request.uri.path(), self.url.path());
        request
    }
}

async fn receive(
    State(requests): State<mpsc::UnboundedSender<Request>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (answer, answered) = oneshot::channel();
    let request = Request {
        uri,
        headers,
        body,
        answer,
    };
    let _ = requests.send(request);
    answered.await.expect("the test answers")
}

impl Request {
    fn header(&self, name: &str) -> &str {
        self.headers[name].to_str().unwrap()
    }

    fn answer(self, answer: impl IntoResponse) {
        self.answer.send(answer.into_response()).unwrap();
    }
}
