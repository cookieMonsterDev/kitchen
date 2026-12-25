//! The [`Node`]: what its shards have in common, and what it shares with other nodes.
//!
//! This file starts and stops it, and finds the settings of a channel. Each of the others has what the
//! node does with one thing, such as the history or its connections. [`memory`] keeps the history and
//! the presence of a node on its own, and [`redis`] shares everything with other nodes.

mod activity;
mod agenda;
mod broadcast;
mod channels;
mod connections;
mod control;
mod delivery;
mod events;
mod feed;
mod history;
mod inbox;
mod info;
mod memory;
mod pattern;
mod presence;
mod redis;
mod stats;
mod status;
mod stripes;
#[cfg(test)]
pub mod testing;
mod users;

use std::{
    num::NonZeroUsize,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use tokio::{
    sync::{Notify, Semaphore},
    time::{sleep, timeout},
};
use uuid::Uuid;

use crate::{
    auth::Auth,
    backend::Backend,
    codes::ClientError,
    config::{Namespace, NodeConfig},
    webhooks::Webhooks,
};
use activity::Activities;
pub use activity::{Actor, Entry};
pub use broadcast::Broadcast;
use channels::Channels;
pub use control::{Control, Order, Target};
use events::Events;
pub use events::{Event, Subject};
pub use feed::{Feed, STATUS_CHANNEL, activity_channel};
pub use history::{PublishOptions, Recovery};
use inbox::Outbox;
pub use inbox::{Arrival, Inbox, Loss, ShardMessage};
pub use info::NodeInfo;
use memory::Memory;
pub use pattern::ChannelPattern;
use redis::Redis;
pub use stats::{Counter, CountersBy, Stats};
pub use status::{Status, Statuses, to_json as status_json};
pub use users::User;
use users::Users;

/// Users that are remembered here while they are offline, when Redis remembers all of them. That is
/// enough for what changes at the moment of an interruption.
const MAX_OFFLINE_WITH_REDIS: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();

/// Time to write down or to send the last changes when the node stops.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Identifies a shard within the node.
pub type ShardIndex = u16;

/// Without Redis, the node keeps everything in its own memory, and nothing waits or fails. With it,
/// several nodes work like one. The methods for channels and users then answer for all of them.
pub struct Node {
    pub config: NodeConfig,
    pub auth: Auth,
    pub backend: Backend,
    pub webhooks: Option<Webhooks>,
    /// What the backend does not know yet, without Redis.
    events: Events,
    pub id: Uuid,
    pub users: Users,
    /// Has a permit for each client whose `connect` may be handled at the same time.
    pub connects: Semaphore,
    started_at: Instant,
    redis: Option<Redis>,
    /// With Redis it only knows who is present on this node.
    memory: Memory,
    /// Those with subscribers on this node.
    pub channels: Channels,
    /// What the clients of this node do.
    pub activities: Activities,
    /// Those that the clients of this node have.
    pub statuses: Statuses,
    /// The users whose statuses somebody on this node watches, as if they were channels.
    pub watched: Channels,
    /// The settings of all [`Feed::Activity`].
    activity_feed: Namespace,
    /// The settings of [`Feed::Status`].
    status_feed: Namespace,
    shards: Vec<Outbox>,
    is_congested: AtomicBool,
    /// Tells those who wait that the node is no longer congested.
    relief: Notify,
}

impl Node {
    /// Returns the node and the inbox of each of its shards.
    pub fn new(
        config: NodeConfig,
        auth: Auth,
        backend: Backend,
        webhooks: Option<Webhooks>,
        shards: usize,
    ) -> (Self, Vec<Inbox>) {
        let (shards, inboxes) = (0..shards).map(|_| inbox::channel()).unzip();
        let mut statuses = config.statuses.clone();
        let redis = config.redis.as_ref();
        let redis = redis.map(|settings| Redis::new(settings, &statuses));
        if redis.is_some() {
            statuses.max_remembered = statuses.max_remembered.min(MAX_OFFLINE_WITH_REDIS);
        }
        let at_once = config.limits.connects_in_progress.get();
        let node = Self {
            users: Users::default(),
            connects: Semaphore::new(at_once.min(Semaphore::MAX_PERMITS)),
            memory: Memory::new(config.limits.idle_channels),
            activities: redis.as_ref().map_or_else(Activities::default, |redis| {
                Activities::for_nodes(Arc::clone(&redis.activities))
            }),
            statuses: Statuses::new(&statuses),
            redis,
            watched: Channels::default(),
            activity_feed: Namespace::default(),
            status_feed: Namespace {
                subscribe: config.statuses.watch,
                ..Namespace::default()
            },
            config,
            auth,
            backend,
            webhooks,
            events: Events::default(),
            id: Uuid::new_v4(),
            started_at: Instant::now(),
            channels: Channels::default(),
            shards,
            is_congested: AtomicBool::default(),
            relief: Notify::new(),
        };
        (node, inboxes)
    }

    /// Finds the settings of a channel.
    pub fn namespace(&self, channel: &str) -> Result<&Namespace, ClientError> {
        let feed = self.feed(channel);
        let channel = match feed {
            Some(Feed::Activity(channel)) => channel,
            _ => channel,
        };
        let max_len = self.config.limits.channel_name_bytes.get();
        if channel.is_empty() || channel.len() > max_len || !channel.is_ascii() {
            return Err(ClientError::BAD_REQUEST);
        }
        if feed == Some(Feed::Status) {
            return Ok(&self.status_feed);
        }
        let namespace = self.config.namespaces.of(channel);
        let namespace = namespace.ok_or(ClientError::UNKNOWN_CHANNEL)?;
        match feed {
            Some(_) if namespace.activity.is_empty() => Err(ClientError::NOT_AVAILABLE),
            Some(_) => Ok(&self.activity_feed),
            None => Ok(namespace),
        }
    }

    /// Keeps the connection to Redis, if the node has one. The node needs this once, on any thread.
    pub async fn run_redis(&self) {
        if let Some(redis) = &self.redis {
            redis.run(self).await;
        }
    }

    /// How often the connection to Redis was interrupted.
    pub fn redis_interruptions(&self) -> u64 {
        let interruptions = self.redis.as_ref().map(|redis| redis.interruptions.get());
        interruptions.unwrap_or_default()
    }

    /// Whether the node can do everything now.
    pub fn is_ready(&self) -> bool {
        self.redis.as_ref().is_none_or(Redis::is_up)
    }

    /// Nanoseconds since the node started, for the limits of rates.
    pub fn nanos(&self) -> u64 {
        self.started_at.elapsed().as_nanos() as u64
    }

    /// Says that all clients have left, because the node stops.
    pub async fn finish(&self) {
        let finish = async {
            if let Some(redis) = &self.redis {
                let delay = self.config.statuses.offline_delay;
                // Others find out after some time if this fails.
                let _ = redis.leave(delay).await;
                return;
            }
            if self.webhooks.is_none() {
                return;
            }
            self.statuses.end_all(|user| self.check_user(user, false));
            self.events.hurry();
            while self.events.pending() > 0 {
                sleep(Duration::from_millis(20)).await;
            }
        };
        let _ = timeout(LEAVE_TIMEOUT, finish).await;
    }
}

/// The name that others already share, or a new one.
fn shared<V>(found: Option<(&Arc<str>, V)>, name: &str) -> Arc<str> {
    found.map_or_else(|| Arc::from(name), |(name, _)| Arc::clone(name))
}

#[cfg(test)]
mod tests {
    use super::{testing::node, *};

    #[test]
    fn a_channel_needs_a_name_of_a_known_namespace() {
        let (node, _inboxes) = node("", 1);
        let too_long = "a".repeat(256);
        for (channel, error) in [
            ("", ClientError::BAD_REQUEST),
            (&too_long, ClientError::BAD_REQUEST),
            ("é", ClientError::BAD_REQUEST),
            (&too_long[1..], ClientError::UNKNOWN_CHANNEL),
        ] {
            assert_eq!(node.namespace(channel).err(), Some(error), "{channel}");
        }
    }
}
