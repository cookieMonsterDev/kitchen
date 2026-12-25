//! A node for unit tests.

use std::{sync::Arc, time::Duration};

use super::{Inbox, Node, NodeConfig};
use crate::{
    auth::Auth,
    backend::Backend,
    config::{self, AllowedOrigins, BackendSettings, Limits, Timeouts, TokenSettings},
    protocol::Publication,
    telemetry::Telemetry,
};

/// A node with namespaces from TOML, and the inboxes of its shards.
pub fn node(namespaces: &str, shards: usize) -> (Arc<Node>, Vec<Inbox>) {
    let config = NodeConfig {
        name: "node".to_owned(),
        namespaces: config::namespaces(namespaces),
        allow_anonymous: true,
        allowed_origins: AllowedOrigins::default(),
        personal_namespace: None,
        timeouts: Timeouts {
            connect: Duration::from_secs(10),
            ping_interval: Duration::from_secs(25),
            pong: Duration::from_secs(8),
            shutdown: Duration::from_secs(30),
        },
        limits: Limits::default(),
    };
    let auth = Auth::new(TokenSettings::default()).unwrap();
    let telemetry = Telemetry::default();
    let backend = Backend::new(BackendSettings::default(), &telemetry).unwrap();
    let (node, inboxes) = Node::new(config, auth, backend, shards);
    (Arc::new(node), inboxes)
}

pub fn message(data: impl Into<bytes::Bytes>) -> Publication {
    Publication {
        data: data.into(),
        ..Publication::default()
    }
}
