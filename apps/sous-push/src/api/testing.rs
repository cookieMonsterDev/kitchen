//! Requests to the API of a node with a database of its own. Nothing here sends what it accepts.

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header, request::Builder},
    middleware::{Next, from_fn_with_state},
};
use serde_json::Value;
use tokio::{sync::Notify, time};
use tokio_util::task::TaskTracker;
use tower::ServiceExt;

use super::{
    Api, ApiConfig, Node, Room, admission::admit_checked_client, client_routes,
    client_tokens::Client, router,
};
use crate::{
    config::{Config, Permission, testing::SECRET},
    dispatch::{Dispatcher, Parts},
    message::Message,
    model::AppName,
    outage::OutageLog,
    providers::Providers,
    reason::Reason,
    rules::Rules,
    shutdown::Shutdown,
    socket::SocketRegistry,
    store::{MessageFilter, MessageSummary, NewMessage, Page, Store, testing::TestDatabase},
    telemetry::{Metrics, Telemetry},
    testing::APP,
    transport::TargetHandle,
    webhooks::{EventBuilder, handoff},
};

pub struct TestApi {
    pub node: Node,
    pub router: Router,
    pub database: TestDatabase,
}

pub struct TestAnswer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    /// `Null` without a body.
    pub body: Value,
}

impl TestAnswer {
    pub fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or_default()
    }

    pub fn message(&self) -> &str {
        self.body["error"]["message"].as_str().unwrap_or_default()
    }
}

fn config(change: impl FnOnce(&mut Config)) -> Config {
    let mut config = Config::for_tests("/unused".as_ref());
    change(&mut config);
    config
}

/// A node that connects to no provider.
fn node(store: Store, config: &Config) -> Node {
    let metrics = Metrics::default();
    let client = reqwest::Client::new();
    let connector = crate::providers::testing::test_connector();
    let providers = Arc::new(Providers::new(
        &config.apps,
        client,
        connector,
        metrics.clone(),
    ));
    let database_outages = Arc::new(OutageLog::new("the database"));
    let dispatcher = Dispatcher::new(Parts {
        records: store.clone(),
        providers: Arc::clone(&providers),
        rules: Arc::new(Rules::new(&config.apps)),
        connect: Box::new(|_, _| TargetHandle::default()),
        events: EventBuilder::new(&config.apps, &config.webhooks),
        event_sender: handoff().0,
        chores: Arc::new(Notify::new()),
        metrics: metrics.clone(),
        database_outages: Arc::clone(&database_outages),
    });
    let shutdown = Shutdown::default();
    let sockets = SocketRegistry::new(metrics.clone(), shutdown.clone());
    Node {
        store,
        dispatcher,
        providers,
        sockets,
        metrics,
        database_outages,
        full_at: Arc::default(),
        tasks: TaskTracker::new(),
        shutdown,
    }
}

fn api_config(node: Node, config: Config) -> ApiConfig {
    ApiConfig {
        node,
        apps: config.apps,
        api_keys: config.api_keys,
        addresses: config.addresses,
        retention: config.retention,
        max_concurrent_requests: config.max_concurrent_requests,
        body_memory: Room::for_bodies(),
        telemetry: Telemetry::default(),
    }
}

impl TestApi {
    pub async fn new() -> Self {
        Self::with(|_| ()).await
    }

    pub async fn with(change: impl FnOnce(&mut Config)) -> Self {
        Self::on(TestDatabase::new(), config(change)).await
    }

    /// The API key has only these permissions, and only for [`APP`].
    pub async fn with_permissions(permissions: impl IntoIterator<Item = Permission>) -> Self {
        Self::with(|config| {
            config.api_keys[0].permissions = permissions.into_iter().collect();
            config.api_keys[0].apps = [AppName::from(APP)].into();
        })
        .await
    }

    async fn on(database: TestDatabase, config: Config) -> Self {
        let node = node(database.open().await, &config);
        Self {
            router: router(api_config(node.clone(), config)),
            node,
            database,
        }
    }

    /// Another node with the same database and this configuration.
    pub async fn restarted(self, change: impl FnOnce(&mut Config)) -> Self {
        self.node.store.close().await;
        Self::on(self.database, config(change)).await
    }

    /// The API for apps, for this client instead of the one of the token.
    pub async fn for_client(client: Client) -> Self {
        Self::for_client_with(client, |_| ()).await
    }

    /// Like [`Self::for_client`], with custom configuration changes.
    pub async fn for_client_with(client: Client, change: impl Fn(&mut Config)) -> Self {
        let mut test = Self::with(&change).await;
        let api = Arc::new(Api::from(&api_config(test.node.clone(), config(&change))));
        let admit = async |State(api): State<Arc<Api>>,
                           Extension(client): Extension<Client>,
                           request: Request,
                           next: Next| {
            admit_checked_client(&api, |_| Ok(client), request, next).await
        };
        let routes = client_routes()
            .route_layer(from_fn_with_state(Arc::clone(&api), admit))
            .layer(Extension(client));
        test.router = routes.with_state(api);
        test
    }

    /// Stores a message as a request does. Without a lease, any node takes it.
    pub async fn accept(&self, message: Message, is_leased: bool) -> Arc<Message> {
        let message = Arc::new(message);
        let new = NewMessage {
            message: Arc::clone(&message),
            waits_for: (!is_leased).then_some((crate::model::now(), Reason::ServerBusy)),
        };
        self.node.store.accept_now(vec![new], None).await.unwrap();
        message
    }

    /// The stored messages of [`APP`] in the order of their IDs.
    pub async fn messages(&self) -> Vec<MessageSummary> {
        let page = Page {
            limit: 100,
            after: None,
        };
        let (app, all) = (APP.into(), MessageFilter::default());
        let page = self.node.store.messages(&app, &all, page).await.unwrap();
        let mut messages = page.messages;
        messages.reverse();
        messages
    }

    pub async fn send(&self, request: Request) -> TestAnswer {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        TestAnswer {
            status: parts.status,
            headers: parts.headers,
            body: if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            },
        }
    }

    pub async fn without_key(&self, method: &str, path: &str) -> TestAnswer {
        let request = Request::builder().method(method).uri(path);
        self.send(request.body(Body::empty()).unwrap()).await
    }

    /// Sends no body.
    pub async fn call(&self, method: &str, path: &str) -> TestAnswer {
        let request = request(method, path).body(Body::empty());
        self.send(request.unwrap()).await
    }

    pub async fn send_json(&self, method: &str, path: &str, body: impl ToString) -> TestAnswer {
        self.send(json_request(method, path, body)).await
    }
}

/// A request with the API key of the tests.
pub fn request(method: &str, path: &str) -> Builder {
    let builder = Request::builder().method(method).uri(path);
    builder.header(header::AUTHORIZATION, format!("Bearer {SECRET}"))
}

pub fn json_request(method: &str, path: &str, body: impl ToString) -> Request {
    let request = request(method, path).header(header::CONTENT_TYPE, "application/json");
    request.body(Body::from(body.to_string())).unwrap()
}

/// Lets this time pass at once. The clock stands still only for a moment, because it jumps whenever
/// nothing runs here, and then every time limit of the database is over.
pub async fn skip(duration: Duration) {
    time::pause();
    time::advance(duration).await;
    time::resume();
}
