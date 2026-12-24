//! Deliveries from a real store to a local receiver.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header::LOCATION},
    response::{IntoResponse, Response},
};
use jiff::{SignedDuration, Timestamp};
use reqwest::redirect::Policy;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use url::Url;

use super::{Endpoint, deliver, retry::MAX_TRIES, run, signature, transport_reason};
use crate::{
    config::WebhookConfig,
    model::{Delivery, Event, EventStatus, EventType, NewEvent, NewUpload, new_id},
    store::{CheckReason, Store, testing::TestDatabase},
    telemetry::Telemetry,
    testing::{LEASE, NO_LIMITS, file, lease_keeper, new_upload},
    worker::Shutdown,
};

const PATIENCE: Duration = Duration::from_secs(10);
const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

/// Its spacing and escapes would not survive being parsed and serialized again.
const PAYLOAD: &str = r#"{ "type" : "upload.completed", "data": {"album": "été \u00e9"} }"#;

#[tokio::test]
async fn delivers_an_event_with_a_verifiable_signature() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    let deliveries = node.deliver_to(&receiver.url);

    let request = receiver.next_request().await;
    let event_id = node.event().await.id;
    assert_eq!(request.body, PAYLOAD);
    assert_eq!(request.header("webhook-id"), event_id);
    assert_eq!(request.header("content-type"), "application/json");
    assert_eq!(request.header("traceparent"), TRACEPARENT);
    let user_agent = format!("sous-files/{}", env!("CARGO_PKG_VERSION"));
    assert_eq!(request.header("user-agent"), user_agent);
    let timestamp: i64 = request.header("webhook-timestamp").parse().unwrap();
    assert!((Timestamp::now().as_second() - timestamp).abs() < 60);
    let signature = signature::sign(&config(&receiver.url).keys, &event_id, timestamp, PAYLOAD);
    assert_eq!(request.header("webhook-signature"), signature);

    request.answer(StatusCode::NO_CONTENT);
    deliveries.stop().await;
    let event = node.event().await;
    assert_eq!(event.status, EventStatus::Delivered);
    assert_eq!(event.tries, 1);
    assert_eq!(event.last_error, None);
}

#[tokio::test]
async fn tries_again_with_the_same_id_after_an_error() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    let deliveries = node.deliver_to(&receiver.url);
    let first = receiver.next_request().await;
    let first_id = first.header("webhook-id").to_owned();
    first.answer((StatusCode::INTERNAL_SERVER_ERROR, "a private detail"));
    deliveries.stop().await;

    let event = node.event().await;
    assert_eq!(event.status, EventStatus::Pending);
    assert_eq!(event.last_error.as_deref(), Some("status 500"));
    let wait = node.wait_for_next_try().await.unwrap();
    assert!(wait < SignedDuration::from_secs(6), "{wait}");

    node.execute("UPDATE events SET due_at = 0").await;
    let deliveries = node.deliver_to(&receiver.url);
    let second = receiver.next_request().await;
    assert_eq!(second.header("webhook-id"), first_id);
    assert_eq!(second.body, PAYLOAD);
    second.answer(StatusCode::OK);
    deliveries.stop().await;
    let event = node.event().await;
    assert_eq!(event.status, EventStatus::Delivered);
    assert_eq!(event.tries, 2);
}

#[tokio::test]
async fn waits_as_long_as_a_busy_receiver_asks() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    let deliveries = node.deliver_to(&receiver.url);
    let request = receiver.next_request().await;
    request.answer((StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "3600")]));
    deliveries.stop().await;

    let wait = node.wait_for_next_try().await.unwrap();
    assert!(wait > SignedDuration::from_mins(59), "{wait}");
}

#[tokio::test]
async fn gives_up_after_the_last_try() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    node.execute(format!("UPDATE events SET tries = {}", MAX_TRIES - 1))
        .await;
    let deliveries = node.deliver_to(&receiver.url);
    let request = receiver.next_request().await;
    request.answer(StatusCode::BAD_GATEWAY);
    deliveries.stop().await;

    let event = node.event().await;
    assert_eq!(event.status, EventStatus::Failed);
    assert_eq!(event.tries, MAX_TRIES);
    assert_eq!(event.last_error.as_deref(), Some("status 502"));
    assert_eq!(node.wait_for_next_try().await, None);
}

#[tokio::test]
async fn treats_a_redirect_as_a_failed_try() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    let deliveries = node.deliver_to(&receiver.url);
    let request = receiver.next_request().await;
    request.answer((StatusCode::TEMPORARY_REDIRECT, [(LOCATION, "/elsewhere")]));
    deliveries.stop().await;

    let event = node.event().await;
    assert_eq!(event.status, EventStatus::Pending);
    assert_eq!(event.last_error.as_deref(), Some("status 307"));
    assert!(receiver.requests.try_recv().is_err(), "no second request");
}

#[tokio::test]
async fn reports_a_result_only_when_it_is_recorded() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    let mut taken = node.store.take_deliveries(1, LEASE).await.unwrap();
    let endpoint = Endpoint {
        config: config(&receiver.url),
        http: http_client(),
    };
    let keeper = lease_keeper(&node.store, &Shutdown::default());
    let delivery = tokio::spawn(deliver(keeper, Arc::new(endpoint), taken.remove(0)));

    let request = receiver.next_request().await;
    node.execute("UPDATE events SET lease_token = 'that of another node'")
        .await;
    request.answer(StatusCode::OK);
    assert_eq!(delivery.await.unwrap(), Err("unrecorded"));
    assert_eq!(node.event().await.status, EventStatus::Pending);
}

#[tokio::test]
async fn finishes_a_running_try_at_shutdown() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    let deliveries = node.deliver_to(&receiver.url);
    let request = receiver.next_request().await;

    let (_, ()) = tokio::join!(deliveries.stop(), async {
        request.answer(StatusCode::OK);
    });
    assert_eq!(node.event().await.status, EventStatus::Delivered);
}

#[tokio::test]
async fn hands_an_unfinished_try_back_when_the_shutdown_takes_too_long() {
    let mut receiver = Receiver::start().await;
    let node = Node::with_event().await;
    let deliveries = node.deliver_to(&receiver.url);
    let _unanswered = receiver.next_request().await;

    deliveries.shutdown.abort.cancel();
    deliveries.stop().await;
    let returned = node.store.take_deliveries(1, LEASE).await.unwrap();
    assert_eq!(returned.len(), 1);
}

#[tokio::test]
async fn names_transport_failures_without_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_url = url_of(&listener);
    drop(listener);
    assert_eq!(failure_reason(&closed_url).await, "cannot connect");

    let mut receiver = Receiver::start().await;
    let (reason, ()) = tokio::join!(failure_reason(&receiver.url), async {
        // The receiver closes the connection of a request that gets no answer.
        drop(receiver.requests.recv().await);
    });
    assert_eq!(reason, "the connection failed");

    let slow = http_client()
        .post(receiver.url.clone())
        .timeout(Duration::from_millis(50))
        .send();
    assert_eq!(transport_reason(&slow.await.unwrap_err()), "timeout");
}

async fn failure_reason(url: &Url) -> String {
    let endpoint = Endpoint {
        config: config(url),
        http: http_client(),
    };
    let delivery = Delivery {
        event_id: new_id("evt"),
        payload: PAYLOAD.to_owned(),
        traceparent: None,
        tries: 1,
    };
    endpoint.send(delivery).await.unwrap_err().reason
}

fn config(url: &Url) -> WebhookConfig {
    WebhookConfig {
        url: url.clone(),
        keys: vec![vec![1; 32], vec![2; 32]],
        max_concurrent_deliveries: 2,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap()
}

/// An endpoint that leaves every answer to the test.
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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url_of(&listener);
        let router = Router::new().fallback(receive).with_state(sender);
        tokio::spawn(async move { axum::serve(listener, router).await });
        Self { url, requests }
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
    requests.send(request).unwrap();
    answered.await.expect("the test answers")
}

fn url_of(listener: &TcpListener) -> Url {
    let address = listener.local_addr().unwrap();
    format!("http://{address}/hooks/secret").parse().unwrap()
}

impl Request {
    fn header(&self, name: &str) -> &str {
        self.headers[name].to_str().unwrap()
    }

    fn answer(self, answer: impl IntoResponse) {
        self.answer.send(answer.into_response()).unwrap();
    }
}

/// A node whose store holds one undelivered event.
struct Node {
    store: Store,
    upload_id: String,
    database: TestDatabase,
}

struct Deliveries {
    shutdown: Shutdown,
    task: JoinHandle<()>,
}

impl Node {
    async fn with_event() -> Self {
        let database = TestDatabase::new();
        let store = database.open().await;
        let upload_id = record_event(&store).await;
        Self {
            store,
            upload_id,
            database,
        }
    }

    fn deliver_to(&self, url: &Url) -> Deliveries {
        let shutdown = Shutdown::default();
        let task = tokio::spawn(run(
            lease_keeper(&self.store, &shutdown),
            config(url),
            http_client(),
            Telemetry::default(),
            shutdown.clone(),
        ));
        Deliveries { shutdown, task }
    }

    async fn event(&self) -> Event {
        let mut events = self
            .store
            .upload("web", &self.upload_id)
            .await
            .unwrap()
            .unwrap()
            .events;
        assert_eq!(events.len(), 1);
        events.remove(0)
    }

    async fn wait_for_next_try(&self) -> Option<SignedDuration> {
        let due_at: Option<i64> = sqlx::query_scalar("SELECT due_at FROM events")
            .fetch_one(&mut self.connect().await)
            .await
            .unwrap();
        due_at.map(|due_at| {
            Timestamp::from_millisecond(due_at)
                .unwrap()
                .duration_since(Timestamp::now())
        })
    }

    async fn execute(&self, sql: impl Into<String>) {
        sqlx::query(sqlx::AssertSqlSafe(sql.into()))
            .execute(&mut self.connect().await)
            .await
            .unwrap();
    }

    async fn connect(&self) -> SqliteConnection {
        let options = SqliteConnectOptions::new().filename(&self.database.path);
        SqliteConnection::connect_with(&options).await.unwrap()
    }
}

impl Deliveries {
    async fn stop(self) {
        self.shutdown.stop.cancel();
        let stopped = timeout(PATIENCE, self.task).await;
        stopped.expect("deliveries stop").unwrap();
    }
}

async fn record_event(store: &Store) -> String {
    let upload = NewUpload {
        traceparent: Some(TRACEPARENT.to_owned()),
        ..new_upload("a.png")
    };
    let upload_id = upload.id.clone();
    store.create_upload(upload, NO_LIMITS).await.unwrap();
    let checks = store
        .take_checks("photos", CheckReason::Schedule, 1, LEASE)
        .await;
    let event = NewEvent {
        id: new_id("evt"),
        kind: EventType::UploadCompleted,
        payload: PAYLOAD.to_owned(),
    };
    store
        .complete_upload(&checks.unwrap()[0].lease, &file(), vec![], vec![event])
        .await
        .unwrap();
    upload_id
}
