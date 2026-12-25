//! What the shards of a node share: the channels, and the way to reach other shards.

mod broadcast;
mod channels;
mod inbox;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering::SeqCst},
};

use bytes::Bytes;
use tokio::sync::Notify;

use crate::{
    codes::ClientError,
    config::{Namespace, Namespaces, Timeouts},
    protocol::{ClientInfo, Encoding},
};
pub use broadcast::Broadcast;
use channels::Channels;
use inbox::Outbox;
pub use inbox::{Inbox, ShardMessage};

/// Bytes that may wait for a shard before the node takes no further messages.
const MAX_WAITING_BYTES: usize = 4 * 1024 * 1024;

/// The longest name of a channel in bytes.
const MAX_CHANNEL_LEN: usize = 255;

/// Connections that a shard may always have more than another before it hands one over. A smaller
/// number would move connections back and forth while there are few.
const TOLERATED_CONNECTIONS: u32 = 16;

/// Identifies a shard within the node.
pub type ShardIndex = u16;

pub struct NodeConfig {
    pub namespaces: Namespaces,
    pub allow_anonymous: bool,
    pub timeouts: Timeouts,
}

pub struct Node {
    pub config: NodeConfig,
    channels: Channels,
    shards: Vec<Outbox>,
    is_congested: AtomicBool,
    /// Tells those who wait that the node is no longer congested.
    relief: Notify,
}

impl Node {
    /// Returns the node and the inbox of each of its shards.
    pub fn new(config: NodeConfig, shards: usize) -> (Self, Vec<Inbox>) {
        let (shards, inboxes) = (0..shards).map(|_| inbox::channel()).unzip();
        let node = Self {
            config,
            channels: Channels::default(),
            shards,
            is_congested: AtomicBool::default(),
            relief: Notify::new(),
        };
        (node, inboxes)
    }

    /// Finds the settings of a channel.
    pub fn namespace(&self, channel: &str) -> Result<&Namespace, ClientError> {
        if channel.is_empty() || channel.len() > MAX_CHANNEL_LEN {
            return Err(ClientError::BAD_REQUEST);
        }
        let namespace = self.config.namespaces.of(channel);
        namespace.ok_or(ClientError::UNKNOWN_CHANNEL)
    }

    /// Sends `data` to every subscriber of the channel. `info` tells them which client it is from.
    pub fn publish(&self, channel: &str, data: Bytes, info: Option<ClientInfo>) {
        self.channels.with(channel, |shards| {
            let broadcast = Arc::new(Broadcast::publication(channel, data, info));
            for shard in shards {
                let message = ShardMessage::Broadcast(Arc::clone(&broadcast));
                let waiting = self.shards[usize::from(*shard)].send(message);
                if waiting > MAX_WAITING_BYTES {
                    self.is_congested.store(true, SeqCst);
                    // The shard may have caught up before it could see the change.
                    self.relieve();
                }
            }
        });
    }

    /// Whether messages arrive faster than a shard can pass them on. Whoever brings further ones
    /// must then wait for [`Self::relieved`], so that the memory for them stays limited.
    pub fn is_congested(&self) -> bool {
        self.is_congested.load(SeqCst)
    }

    /// Waits until the node is no longer congested.
    pub async fn relieved(&self) {
        self.relief.notified().await;
    }

    /// Waits if the node is congested, but only once. Clients that send without a pause can make
    /// it congested again at once, and would otherwise keep out everybody else.
    pub async fn admit(&self) {
        let relieved = self.relief.notified();
        if self.is_congested() {
            relieved.await;
        }
    }

    /// Ends a congestion once every shard has caught up. A shard calls it after it took messages.
    pub fn relieve(&self) {
        let has_caught_up = |shard: &Outbox| shard.waiting_bytes() <= MAX_WAITING_BYTES / 2;
        if self.is_congested() && self.shards.iter().all(has_caught_up) {
            self.is_congested.store(false, SeqCst);
            self.relief.notify_waiters();
        }
    }

    /// Chooses the shard of a new connection, and counts the connection there. It is the one where
    /// it arrived, unless that has clearly more connections than another.
    pub fn place(&self, arrived_at: ShardIndex) -> ShardIndex {
        let shards = (0..).zip(&self.shards);
        let least = shards
            .map(|(index, shard)| (shard.connections(), index))
            .min();
        let (least, emptiest) = least.expect("a node has shards");
        let own = self.shards[usize::from(arrived_at)].connections();
        // About three percent more do not matter.
        let is_uneven = own > least + least / 32 + TOLERATED_CONNECTIONS;
        let shard = if is_uneven { emptiest } else { arrived_at };
        self.shards[usize::from(shard)].add_connection();
        shard
    }

    /// Ends what [`Self::place`] started.
    pub fn remove_connection(&self, shard: ShardIndex) {
        self.shards[usize::from(shard)].remove_connection();
    }

    /// Gives a connection to the shard that [`Self::place`] has chosen.
    pub fn hand_over(&self, shard: ShardIndex, stream: std::net::TcpStream, encoding: Encoding) {
        self.shards[usize::from(shard)].send(ShardMessage::Connection(stream, encoding));
    }

    /// Makes the publications of the channel reach the shard. Returns the shared name.
    pub fn join(&self, channel: &str, shard: ShardIndex) -> Arc<str> {
        self.channels.join(channel, shard)
    }

    /// Ends what [`Self::join`] started.
    pub fn leave(&self, channel: &str, shard: ShardIndex) {
        self.channels.leave(channel, shard);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        task::{Context, Waker},
        time::Duration,
    };

    use super::*;

    fn node() -> (Node, Vec<Inbox>) {
        let timeout = Duration::from_secs(1);
        let config = NodeConfig {
            namespaces: Namespaces::default(),
            allow_anonymous: true,
            timeouts: Timeouts {
                connect: timeout,
                ping_interval: timeout,
                pong: timeout,
            },
        };
        Node::new(config, 2)
    }

    #[test]
    fn is_congested_until_the_shard_has_caught_up() {
        let (node, mut inboxes) = node();
        node.join("news", 1);
        let data = Bytes::from(vec![b'1'; MAX_WAITING_BYTES / 8]);
        for _ in 0..7 {
            node.publish("news", data.clone(), None);
            assert!(!node.is_congested());
        }
        node.publish("news", data.clone(), None);
        assert!(node.is_congested());
        let mut waiting = pin!(node.admit());
        let mut context = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut context).is_pending());

        let mut messages = Vec::new();
        inboxes[1].try_receive(&mut messages, 3);
        node.relieve();
        assert!(node.is_congested());
        inboxes[1].try_receive(&mut messages, 2);
        node.relieve();
        assert!(!node.is_congested());

        // Who has waited once goes ahead, even if others were faster.
        for _ in 0..8 {
            node.publish("news", data.clone(), None);
        }
        assert!(node.is_congested());
        assert!(waiting.as_mut().poll(&mut context).is_ready());

        // Nothing waits for a shard that has stopped.
        inboxes.truncate(1);
        node.publish("news", data, None);
        node.relieve();
        assert!(!node.is_congested());
    }

    #[test]
    fn connections_are_spread_over_the_shards() {
        let (node, _inboxes) = node();
        let mut connections = [0; 2];
        for _ in 0..1000 {
            connections[usize::from(node.place(0))] += 1;
        }
        assert!(connections[0] - connections[1] < 35, "{connections:?}");
        node.remove_connection(0);
    }

    #[test]
    fn a_channel_needs_a_name_of_a_known_namespace() {
        let (node, _inboxes) = node();
        let too_long = "a".repeat(MAX_CHANNEL_LEN + 1);
        for (channel, error) in [
            ("", ClientError::BAD_REQUEST),
            (&too_long, ClientError::BAD_REQUEST),
            (&too_long[1..], ClientError::UNKNOWN_CHANNEL),
        ] {
            assert_eq!(node.namespace(channel).err(), Some(error), "{channel}");
        }
    }
}
