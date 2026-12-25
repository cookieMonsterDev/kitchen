//! A node for unit tests, and help with those of the feeds.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::time::sleep;
use uuid::Uuid;

use super::{Inbox, Node, agenda::WINDOW};
use crate::{
    auth::Auth,
    backend::Backend,
    config::{
        self, Access, AllowedOrigins, BackendSettings, Limits, NodeConfig, RedisSettings,
        StatusSettings, Timeouts, TokenSettings,
    },
    protocol::Publication,
    telemetry::Telemetry,
    webhooks::Webhooks,
};

/// Namespaces from TOML, and two statuses that everybody may watch.
fn config(namespaces: &str) -> NodeConfig {
    NodeConfig {
        name: "node".to_owned(),
        namespaces: config::namespaces(namespaces),
        allow_anonymous: true,
        allowed_origins: AllowedOrigins::default(),
        personal_namespace: None,
        statuses: StatusSettings {
            names: vec!["ready".to_owned(), "busy".to_owned()],
            watch: Access::Everyone,
            ..StatusSettings::default()
        },
        redis: None,
        timeouts: Timeouts {
            connect: Duration::from_secs(10),
            ping_interval: Duration::from_secs(25),
            pong: Duration::from_secs(8),
            shutdown: Duration::from_secs(30),
        },
        limits: Limits::default(),
    }
}

/// A node, and the inboxes of its shards.
pub fn node(namespaces: &str, shards: usize) -> (Arc<Node>, Vec<Inbox>) {
    start(config(namespaces), None, shards)
}

/// A node that has settings for Redis, but no connection to it.
pub fn node_with(redis: RedisSettings, webhooks: Webhooks) -> (Arc<Node>, Vec<Inbox>) {
    let config = NodeConfig {
        redis: Some(redis),
        ..config("[default]")
    };
    start(config, Some(webhooks), 1)
}

fn start(config: NodeConfig, webhooks: Option<Webhooks>, shards: usize) -> (Arc<Node>, Vec<Inbox>) {
    let auth = Auth::new(TokenSettings::default()).unwrap();
    let telemetry = Telemetry::default();
    let backend = Backend::new(BackendSettings::default(), &telemetry).unwrap();
    let (node, inboxes) = Node::new(config, auth, backend, webhooks, shards);
    (Arc::new(node), inboxes)
}

/// How late the messages of a feed may be.
pub const PATIENCE: Duration = Duration::from_millis(55);

/// What a feed has told so far.
pub type Messages<T> = Arc<Mutex<Vec<T>>>;

/// Takes the messages of a feed after enough time for one more.
pub async fn told<T>(messages: &Messages<T>) -> Vec<T> {
    sleep(WINDOW + 2 * PATIENCE).await;
    std::mem::take(&mut *messages.lock().unwrap())
}

pub fn id(number: usize) -> Uuid {
    Uuid::from_u128(number as u128)
}

pub fn message(data: impl Into<bytes::Bytes>) -> Publication {
    Publication {
        data: data.into(),
        ..Publication::default()
    }
}
