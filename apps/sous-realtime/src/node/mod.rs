//! What the shards of a node share: the channels with their history and presence, and the way to
//! reach other shards.

mod broadcast;
mod channels;
mod control;
mod inbox;
mod memory;
mod stats;
mod stripes;
#[cfg(test)]
pub mod testing;
mod users;

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use tokio::{
    sync::{Notify, Semaphore, mpsc, oneshot},
    time::sleep,
};
use uuid::Uuid;

use crate::{
    auth::Auth,
    backend::Backend,
    codes::ClientError,
    config::{AllowedOrigins, Limits, Namespace, Namespaces, Timeouts},
    protocol::{
        ClientInfo, HistoryRequest, HistoryResult, Presence, PresenceResult, PresenceStatsResult,
        Publication, Push, StreamPosition,
    },
    shard::SessionId,
};
pub use broadcast::Broadcast;
use channels::Channels;
pub use control::{Control, Order, Target};
use inbox::Outbox;
pub use inbox::{Arrival, ChannelFilter, Inbox, ShardMessage};
use memory::Memory;
pub use stats::{Counter, CountersBy, Stats};
pub use users::User;
use users::Users;

/// Bytes that may wait for a shard before the node takes no further messages.
const MAX_WAITING_BYTES: usize = 4 * 1024 * 1024;

/// Connections that a shard may always have more than another before it hands one over. A smaller
/// number would move connections back and forth while there are few.
const TOLERATED_CONNECTIONS: u32 = 16;

/// About how long what has expired stays in the memory.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(5);

/// Identifies a shard within the node.
pub type ShardIndex = u16;

pub struct NodeConfig {
    pub name: String,
    pub namespaces: Namespaces,
    pub allow_anonymous: bool,
    pub allowed_origins: AllowedOrigins,
    pub personal_namespace: Option<String>,
    pub timeouts: Timeouts,
    pub limits: Limits,
}

/// How a message is published.
#[derive(Clone, Debug, Default)]
pub struct PublishOptions {
    /// Another message to the channel with the same key is not published for five minutes.
    pub idempotency_key: Option<String>,
    pub skip_history: bool,
    /// With a history, a message is not published when its version is not above that of the last
    /// one. Zero means that it has none.
    pub version: u64,
    /// Versions of different epochs are not compared.
    pub version_epoch: String,
}

/// What a client that subscribes gets of the history.
#[derive(Clone, Debug, PartialEq)]
pub struct Recovery {
    /// Where the channel is. The publications after it arrive at the shard.
    pub position: StreamPosition,
    /// What the client missed, from the oldest to the newest.
    pub publications: Vec<Publication>,
    /// Whether that is everything. If not, there are no publications.
    pub is_complete: bool,
}

/// What the server API tells about a node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    pub id: Uuid,
    pub name: String,
    pub connections: u32,
    pub users: u32,
    pub subscriptions: u32,
    pub channels: u32,
    pub uptime_seconds: u32,
}

/// The methods for channels are `async` and can fail, although nothing in this memory waits or
/// fails, because other nodes will share the channels.
pub struct Node {
    pub config: NodeConfig,
    pub auth: Auth,
    pub backend: Backend,
    pub id: Uuid,
    pub users: Users,
    /// Has a permit for each client whose `connect` may be handled at the same time.
    pub connects: Semaphore,
    started_at: Instant,
    memory: Memory,
    pub channels: Channels,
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
        shards: usize,
    ) -> (Self, Vec<Inbox>) {
        let (shards, inboxes) = (0..shards).map(|_| inbox::channel()).unzip();
        let node = Self {
            users: Users::default(),
            connects: Semaphore::new(config.limits.connects_in_progress.get()),
            memory: Memory::new(config.limits.idle_channels),
            config,
            auth,
            backend,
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
        let max_len = self.config.limits.channel_name_bytes.get();
        if channel.is_empty() || channel.len() > max_len || !channel.is_ascii() {
            return Err(ClientError::BAD_REQUEST);
        }
        let namespace = self.config.namespaces.of(channel);
        namespace.ok_or(ClientError::UNKNOWN_CHANNEL)
    }

    /// Publishes a message to the channel, whoever sent it. Returns where it is in the history, or
    /// zero without one. When it was published before, that is the earlier position.
    ///
    /// Here and below, `namespace` is that of the channel.
    pub async fn publish(
        &self,
        channel: &str,
        namespace: &Namespace,
        publication: Publication,
        options: PublishOptions,
    ) -> Result<StreamPosition, ClientError> {
        let has_history = namespace.has_history() && !options.skip_history;
        if !has_history && options.idempotency_key.is_none() {
            self.broadcast(channel, publication.into(), StreamPosition::default());
            return Ok(StreamPosition::default());
        }
        let history = has_history.then_some(namespace);
        let position = self.memory.publish(
            channel,
            history,
            publication,
            &options,
            |stored, position| {
                self.broadcast(channel, stored.into(), position);
            },
        );
        Ok(position)
    }

    /// Returns a part of the history of the channel, with as many publications as fit into
    /// `max_bytes`, but at least one. The caller checks that there is a history.
    pub async fn history(
        &self,
        namespace: &Namespace,
        request: &HistoryRequest,
        max_bytes: usize,
    ) -> Result<HistoryResult, ClientError> {
        self.memory.history(namespace, request, max_bytes)
    }

    /// Takes the publications of the channel away. Its position stays.
    pub async fn remove_history(&self, channel: &str) -> Result<(), ClientError> {
        self.memory.remove_history(channel);
        Ok(())
    }

    /// Returns where the channel is, and what was published after `since`. The shard has to
    /// [`Self::join`] the channel before that, so that nothing is lost in between. Nothing is
    /// recovered if it would take more than `max_bytes`. The caller checks that there is a history.
    pub async fn recover(
        &self,
        channel: &str,
        namespace: &Namespace,
        since: Option<&StreamPosition>,
        max_bytes: usize,
    ) -> Result<Recovery, ClientError> {
        Ok(self.memory.recover(channel, namespace, since, max_bytes))
    }

    /// Adds a client to the presence of the channel, or renews it.
    pub async fn enter(&self, channel: &str, client: &ClientInfo) -> Result<(), ClientError> {
        self.memory.enter(channel, client);
        Ok(())
    }

    /// Ends what [`Self::enter`] started.
    pub async fn exit(&self, channel: &str, client: &str) -> Result<(), ClientError> {
        self.memory.exit(channel, client);
        Ok(())
    }

    pub async fn presence(&self, channel: &str) -> Result<PresenceResult, ClientError> {
        Ok(self.memory.presence(channel))
    }

    pub async fn presence_stats(&self, channel: &str) -> Result<PresenceStatsResult, ClientError> {
        Ok(self.memory.presence_stats(channel))
    }

    /// Tells the subscribers who want to know it that a client joined the channel.
    pub async fn announce_join(&self, channel: &str, client: ClientInfo) {
        let push = Push {
            join: Some(Presence { info: Some(client) }),
            ..Push::default()
        };
        self.broadcast(channel, push, StreamPosition::default());
    }

    /// Tells the subscribers who want to know it that a client left the channel.
    pub async fn announce_leave(&self, channel: &str, client: ClientInfo) {
        let push = Push {
            leave: Some(Presence { info: Some(client) }),
            ..Push::default()
        };
        self.broadcast(channel, push, StreamPosition::default());
    }

    /// Does something to the connections of a user. They may still be on it when this returns.
    pub async fn control(&self, target: Target, order: Order) -> Result<(), ClientError> {
        let control = Arc::new(Control { target, order });
        for shard in &self.shards {
            shard.send(ShardMessage::Control(Arc::clone(&control)));
        }
        Ok(())
    }

    /// Returns the channels with subscribers that pass the filter, and the number of these.
    pub async fn channels(
        &self,
        filter: ChannelFilter,
    ) -> Result<BTreeMap<String, u32>, ClientError> {
        let (sender, mut answers) = mpsc::unbounded_channel();
        for shard in &self.shards {
            shard.send(ShardMessage::ListChannels(
                Arc::clone(&filter),
                sender.clone(),
            ));
        }
        drop(sender);
        let mut channels = BTreeMap::new();
        while let Some((channel, subscribers)) = answers.recv().await {
            *channels.entry(channel).or_default() += subscribers;
        }
        Ok(channels)
    }

    /// Describes every node. There is only this one so far.
    pub async fn info(&self) -> Result<Vec<NodeInfo>, ClientError> {
        Ok(vec![self.own_info()])
    }

    /// Describes this node.
    fn own_info(&self) -> NodeInfo {
        NodeInfo {
            id: self.id,
            name: self.config.name.clone(),
            connections: self.connections(),
            users: self.users.len(),
            subscriptions: self.subscriptions(),
            channels: self.channels.len(),
            uptime_seconds: self.started_at.elapsed().as_secs() as u32,
        }
    }

    /// What has happened on each shard.
    pub fn stats(&self) -> impl Iterator<Item = &Stats> {
        self.shards.iter().map(|shard| &**shard.stats())
    }

    pub fn stats_of(&self, shard: ShardIndex) -> Arc<Stats> {
        Arc::clone(self.shards[usize::from(shard)].stats())
    }

    /// Nanoseconds since the node started, for the limits of rates.
    pub fn nanos(&self) -> u64 {
        self.started_at.elapsed().as_nanos() as u64
    }

    pub fn connections(&self) -> u32 {
        self.shards.iter().map(Outbox::connections).sum()
    }

    pub fn subscriptions(&self) -> u32 {
        self.stats().map(|stats| stats.subscriptions.get()).sum()
    }

    /// Whether there are as many connections as the node may have.
    pub fn is_full(&self) -> bool {
        let limit = self.config.limits.connections;
        limit.is_some_and(|limit| self.connections() >= limit.get())
    }

    /// About how much memory the messages take that no shard has passed on yet.
    pub fn waiting_bytes(&self) -> usize {
        self.shards.iter().map(Outbox::waiting_bytes).sum()
    }

    /// Sends a push to every subscriber of the channel. `position` is zero without a history.
    fn broadcast(&self, channel: &str, push: Push, position: StreamPosition) {
        self.channels.with(channel, |shards| {
            let broadcast = Arc::new(Broadcast::new(channel, push, position));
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
        self.add_connection(shard);
        shard
    }

    /// Counts a connection that has to stay on the shard where it arrived.
    pub fn add_connection(&self, shard: ShardIndex) {
        self.shards[usize::from(shard)].add_connection();
    }

    /// Ends what [`Self::place`] or [`Self::add_connection`] started.
    pub fn remove_connection(&self, shard: ShardIndex) {
        self.shards[usize::from(shard)].remove_connection();
    }

    /// Gives a connection to the shard that [`Self::place`] has chosen.
    pub fn hand_over(&self, shard: ShardIndex, arrival: Arrival<std::net::TcpStream>) {
        self.shards[usize::from(shard)].send(ShardMessage::Arrival(Box::new(arrival)));
    }

    /// Gives a message to the client with this session. Returns whether there is one.
    pub async fn pass_on(&self, session: SessionId, message: Bytes) -> bool {
        let Some(shard) = self.shards.get(usize::from(session.shard)) else {
            return false;
        };
        let (sender, answer) = oneshot::channel();
        shard.send(ShardMessage::Request(session, message, sender));
        answer.await.unwrap_or(false)
    }

    /// Makes the publications of the channel reach the shard. Returns the shared name.
    pub fn join(&self, channel: &str, shard: ShardIndex) -> Arc<str> {
        self.channels.join(channel, shard)
    }

    /// Ends what [`Self::join`] started.
    pub fn leave(&self, channel: &str, shard: ShardIndex) {
        let namespace = self.history_of(channel);
        if let Some(namespace) = namespace {
            self.memory.keep_position(channel, namespace);
        }
        let was_last = self.channels.leave(channel, shard);
        if was_last && namespace.is_some() {
            self.memory.rest(channel);
        }
    }

    /// Frees the memory of what has expired, again and again. The node needs this once, on any
    /// thread.
    pub async fn clean_up(&self) {
        let has_positions =
            |channel: &str| self.history_of(channel).is_some() && self.channels.contains(channel);
        loop {
            self.memory.clean_up(has_positions).await;
            sleep(CLEANUP_INTERVAL).await;
        }
    }

    /// The settings of the channel, if it has a history.
    fn history_of(&self, channel: &str) -> Option<&Namespace> {
        let namespace = self.namespace(channel).ok()?;
        namespace.has_history().then_some(namespace)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroUsize,
        pin::pin,
        task::{Context, Waker},
    };

    use super::{
        stripes::Stripes,
        testing::{message, node},
        *,
    };

    #[tokio::test]
    async fn is_congested_until_the_shard_has_caught_up() {
        let (node, mut inboxes) = node("[default]", 2);
        node.join("news", 1);
        let data = Bytes::from(vec![b'1'; MAX_WAITING_BYTES / 8]);
        let publish = async || {
            let message = message(data.clone());
            let namespace = node.namespace("news").unwrap();
            let result = node.publish("news", namespace, message, PublishOptions::default());
            result.await.unwrap();
        };
        for _ in 0..7 {
            publish().await;
            assert!(!node.is_congested());
        }
        publish().await;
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
            publish().await;
        }
        assert!(node.is_congested());
        assert!(waiting.as_mut().poll(&mut context).is_ready());

        // Nothing waits for a shard that has stopped.
        inboxes.truncate(1);
        publish().await;
        node.relieve();
        assert!(!node.is_congested());
    }

    const HISTORY: &str = r#"
        [default]
        history_size = 10
        history_ttl = "1h"
        history_meta_ttl = "2h"
        [plain]
    "#;

    #[tokio::test]
    async fn subscribers_get_the_position_of_a_publication() {
        let (node, mut inboxes) = node(HISTORY, 1);
        node.join("news", 0);
        let namespace = node.namespace("news").unwrap();
        let start = node.recover("news", namespace, None, usize::MAX);
        let start = start.await.unwrap().position;
        let mut options = PublishOptions::default();
        for skip_history in [false, true] {
            options.skip_history = skip_history;
            let result = node.publish("news", namespace, message("1"), options.clone());
            result.await.unwrap();
        }
        let mut messages = Vec::new();
        inboxes[0].try_receive(&mut messages, 10);
        let positions = messages.iter().map(|message| match message {
            ShardMessage::Broadcast(broadcast) => broadcast.position.clone(),
            _ => panic!("not a broadcast"),
        });
        let first = StreamPosition { offset: 1, ..start };
        assert!(positions.eq([first, StreamPosition::default()]));
    }

    /// Cleans up once after some time.
    fn clean_up_after(node: &mut Arc<Node>, time: Duration) {
        Arc::get_mut(node).unwrap().memory.advance(time);
        let mut cleanup = pin!(node.clean_up());
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..1000 {
            assert!(cleanup.as_mut().poll(&mut context).is_pending());
        }
    }

    #[tokio::test]
    async fn the_cleanup_spares_the_positions_that_subscribers_have() {
        let (mut node, _inboxes) = node(HISTORY, 1);
        let recover = async |node: &Node, channel, since| {
            let namespace = node.namespace(channel).unwrap();
            let recovery = node.recover(channel, namespace, since, usize::MAX);
            recovery.await.unwrap()
        };
        let mut positions = Vec::new();
        for channel in ["left", "joined"] {
            node.join(channel, 0);
            positions.push(recover(&node, channel, None).await.position);
        }
        let is_known = async |node: &Node, channel, position| {
            recover(node, channel, Some(position)).await.is_complete
        };

        // A client that has just left may come back.
        Arc::get_mut(&mut node)
            .unwrap()
            .memory
            .advance(Duration::from_hours(3));
        node.leave("left", 0);
        clean_up_after(&mut node, Duration::ZERO);
        assert!(is_known(&node, "left", &positions[0]).await);

        clean_up_after(&mut node, Duration::from_hours(3));
        assert!(!is_known(&node, "left", &positions[0]).await);
        assert!(is_known(&node, "joined", &positions[1]).await);
    }

    #[tokio::test]
    async fn only_channels_without_subscribers_push_out_idle_ones() {
        const LIMIT: usize = 5_000;
        let (mut node, _inboxes) = node(HISTORY, 2);
        Arc::get_mut(&mut node).unwrap().memory = Memory::new(NonZeroUsize::new(LIMIT).unwrap());
        let recover = async |node: &Node, channel: &str, since| {
            let namespace = node.namespace(channel).unwrap();
            let recovery = node.recover(channel, namespace, since, usize::MAX);
            recovery.await.unwrap()
        };
        let mut busy = Vec::new();
        for number in 0..4 * LIMIT {
            let channel = number.to_string();
            node.join(&channel, 0);
            node.join(&channel, 1);
            let position = recover(&node, &channel, None).await.position;
            busy.push((channel, position));
        }
        // The first visit finds all of them with subscribers.
        clean_up_after(&mut node, Duration::ZERO);
        let idle = recover(&node, "idle", None).await.position;
        clean_up_after(&mut node, Duration::from_secs(1));
        busy.iter().for_each(|(channel, _)| node.leave(channel, 0));
        clean_up_after(&mut node, Duration::ZERO);
        assert!(recover(&node, "idle", Some(&idle)).await.is_complete);

        busy.iter().for_each(|(channel, _)| node.leave(channel, 1));
        clean_up_after(&mut node, Duration::ZERO);
        let mut known = 0;
        for (channel, position) in &busy {
            let recovery = recover(&node, channel, Some(position)).await;
            known += usize::from(recovery.is_complete);
        }
        assert!(known <= LIMIT + Stripes::<()>::COUNT, "{known}");
    }

    #[test]
    fn connections_are_spread_over_the_shards() {
        let (node, _inboxes) = node("", 2);
        let mut connections = [0; 2];
        for _ in 0..1000 {
            connections[usize::from(node.place(0))] += 1;
        }
        assert!(connections[0] - connections[1] < 35, "{connections:?}");
        node.remove_connection(0);
    }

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
