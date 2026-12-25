//! What the shards of a node share: the channels with their history and presence, and the way to
//! reach other shards.

mod activity;
mod agenda;
mod broadcast;
mod channels;
mod control;
mod events;
mod feed;
mod inbox;
mod memory;
mod pattern;
mod redis;
mod stats;
mod status;
mod stripes;
#[cfg(test)]
pub mod testing;
mod users;

use std::{
    collections::BTreeMap,
    future::ready,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::future::try_join_all;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Notify, Semaphore, mpsc, oneshot},
    time::{sleep, timeout},
};
use uuid::Uuid;

use crate::{
    auth::Auth,
    backend::Backend,
    codes::ClientError,
    config::{
        AllowedOrigins, Limits, Namespace, Namespaces, RedisSettings, StatusSettings, Timeouts,
    },
    protocol::{
        ClientInfo, HistoryRequest, HistoryResult, PresenceResult, PresenceStatsResult,
        Publication, Push, StreamPosition,
    },
    shard::SessionId,
    webhooks::Webhooks,
};
use activity::{Activities, Changes};
pub use activity::{Actor, Entry};
pub use broadcast::Broadcast;
use channels::Channels;
pub use control::{Control, Order, Target};
use events::Events;
pub use events::{Event, Subject};
pub use feed::{Feed, STATUS_CHANNEL, activity_channel};
use inbox::Outbox;
pub use inbox::{Arrival, Inbox, Loss, ShardMessage};
use memory::Memory;
pub use pattern::ChannelPattern;
use redis::{Present, Redis};
pub use stats::{Counter, CountersBy, Stats};
pub use status::{Status, Statuses, to_json as status_json};
pub use users::User;
use users::Users;

/// Bytes that may wait for a shard before the node takes no further messages.
const MAX_WAITING_BYTES: usize = 4 * 1024 * 1024;

/// Connections that a shard may always have more than another before it hands one over. A smaller
/// number would move connections back and forth while there are few.
const TOLERATED_CONNECTIONS: u32 = 16;

/// Users that are remembered here while they are offline, when Redis remembers all of them. That is
/// enough for what changes at the moment of an interruption.
const MAX_OFFLINE_WITH_REDIS: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();

/// Time to write down or to send the last changes when the node stops.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(5);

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
    pub statuses: StatusSettings,
    /// What the node shares with others, if there are others.
    pub redis: Option<RedisSettings>,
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: Uuid,
    pub name: String,
    pub connections: u32,
    pub users: u32,
    pub subscriptions: u32,
    pub channels: u32,
    pub uptime_seconds: u32,
}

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

    /// The feed with this name. While the app uses no activity or no statuses, their names are like
    /// any other.
    pub fn feed<'a>(&self, channel: &'a str) -> Option<Feed<'a>> {
        Feed::of(channel).filter(|feed| match feed {
            Feed::Activity(_) => self.config.namespaces.have_activity(),
            Feed::Status => self.statuses.is_enabled(),
        })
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
        if self.feed(channel).is_some() {
            return Err(ClientError::NOT_AVAILABLE);
        }
        let has_history = namespace.has_history() && !options.skip_history;
        if let Some(redis) = &self.redis {
            let history = has_history.then_some(namespace);
            let published = redis.publish(channel, history, &publication, &options);
            return Ok(published.await?);
        }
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
        match &self.redis {
            Some(redis) => redis.history(namespace, request, max_bytes).await,
            None => self.memory.history(namespace, request, max_bytes),
        }
    }

    /// Takes the publications of the channel away. Its position stays.
    pub async fn remove_history(&self, channel: &str) -> Result<(), ClientError> {
        match &self.redis {
            Some(redis) => redis.remove_history(channel).await?,
            None => self.memory.remove_history(channel),
        }
        Ok(())
    }

    /// Returns where the channel is, and what was published after `since`. The caller waits for
    /// [`Self::joined`] before that, so that nothing is lost in between. Nothing is recovered if it
    /// would take more than `max_bytes`. The caller checks that there is a history.
    pub async fn recover(
        &self,
        channel: &str,
        namespace: &Namespace,
        since: Option<&StreamPosition>,
        max_bytes: usize,
    ) -> Result<Recovery, ClientError> {
        match &self.redis {
            Some(redis) => Ok(redis.recover(channel, namespace, since, max_bytes).await?),
            None => Ok(self.memory.recover(channel, namespace, since, max_bytes)),
        }
    }

    /// Adds a client to the presence of the channel, or renews it. `announces` says whether others
    /// are to learn when it is gone together with its node.
    pub async fn enter(
        &self,
        channel: &str,
        client: &ClientInfo,
        announces: bool,
    ) -> Result<(), ClientError> {
        self.memory.enter(channel, client, announces);
        if let Some(redis) = &self.redis {
            let present = Present {
                client: client.clone(),
                announces,
                returns: false,
            };
            let place = (channel.into(), client.client.as_str().into());
            redis.presence.add(place, Some(present));
            redis.presence.written().await?;
        }
        Ok(())
    }

    /// Ends what [`Self::enter`] started.
    pub fn exit(&self, channel: &str, client: &str) {
        self.memory.exit(channel, client);
        if let Some(redis) = &self.redis {
            redis.presence.add((channel.into(), client.into()), None);
        }
    }

    pub async fn presence(&self, channel: &str) -> Result<PresenceResult, ClientError> {
        match &self.redis {
            Some(redis) => Ok(redis.presence(channel).await?),
            None => Ok(self.memory.presence(channel)),
        }
    }

    pub async fn presence_stats(&self, channel: &str) -> Result<PresenceStatsResult, ClientError> {
        match &self.redis {
            Some(redis) => Ok(redis.presence_stats(channel).await?),
            None => Ok(self.memory.presence_stats(channel)),
        }
    }

    /// Tells the subscribers who want to know it that a client joined the channel.
    pub async fn announce_join(&self, channel: &str, client: ClientInfo) {
        match &self.redis {
            Some(redis) => redis.announce(channel, &client, true).await,
            None => self.broadcast(channel, Push::join(client), StreamPosition::default()),
        }
    }

    /// Tells the subscribers who want to know it that a client left the channel.
    pub async fn announce_leave(&self, channel: &str, client: ClientInfo) {
        match &self.redis {
            Some(redis) => redis.announce(channel, &client, false).await,
            None => self.broadcast(channel, Push::leave(client), StreamPosition::default()),
        }
    }

    /// Does something to the connections of a user. They may still be on it when this returns.
    pub async fn control(&self, target: Target, order: Order) -> Result<(), ClientError> {
        let control = Control { target, order };
        match &self.redis {
            Some(redis) => redis.control(self.id, control).await?,
            None => self.control_here(control),
        }
        Ok(())
    }

    fn control_here(&self, control: Control) {
        let control = Arc::new(control);
        for shard in &self.shards {
            shard.send(ShardMessage::Control(Arc::clone(&control)));
        }
    }

    /// Lets all clients that are here now connect again, so that what they may do is checked again.
    fn renew_clients(&self) {
        for shard in &self.shards {
            shard.send(ShardMessage::RenewClients);
        }
    }

    /// Returns the channels with subscribers whose names fit, and the number of these.
    pub async fn channels(
        &self,
        pattern: ChannelPattern,
    ) -> Result<BTreeMap<String, u32>, ClientError> {
        let nodes = match &self.redis {
            Some(redis) => redis.channels(self.id, pattern).await?,
            None => vec![self.channels_here(pattern).await],
        };
        let mut channels = BTreeMap::new();
        for (channel, subscribers) in nodes.into_iter().flatten() {
            *channels.entry(channel).or_default() += subscribers;
        }
        Ok(channels)
    }

    async fn channels_here(&self, pattern: ChannelPattern) -> BTreeMap<String, u32> {
        let (sender, mut answers) = mpsc::unbounded_channel();
        let pattern = Arc::new(pattern);
        for shard in &self.shards {
            let pattern = Arc::clone(&pattern);
            shard.send(ShardMessage::ListChannels(pattern, sender.clone()));
        }
        drop(sender);
        let mut channels = BTreeMap::new();
        while let Some((channel, subscribers)) = answers.recv().await {
            *channels.entry(channel).or_default() += subscribers;
        }
        channels
    }

    /// Describes every node.
    pub async fn info(&self) -> Result<Vec<NodeInfo>, ClientError> {
        let mut nodes = match &self.redis {
            Some(redis) => redis.nodes().await?,
            None => Vec::new(),
        };
        // What others know about this one is a little older.
        nodes.retain(|node| node.id != self.id);
        nodes.push(self.own_info());
        Ok(nodes)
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
            self.send(shards, Broadcast::new(channel, push, position));
        });
    }

    /// Tells the subscribers of the channel who must not miss it that something is lost.
    fn lose(&self, channel: &str, loss: Loss) {
        self.channels.with(channel, |shards| {
            let channel: Arc<str> = channel.into();
            for shard in shards {
                let lost = ShardMessage::Lost(Arc::clone(&channel), loss);
                self.shards[usize::from(*shard)].send(lost);
            }
        });
    }

    fn send(&self, shards: &[ShardIndex], broadcast: Broadcast) {
        let broadcast = Arc::new(broadcast);
        for shard in shards {
            let message = ShardMessage::Broadcast(Arc::clone(&broadcast));
            let waiting = self.shards[usize::from(*shard)].send(message);
            if waiting > MAX_WAITING_BYTES {
                self.is_congested.store(true, SeqCst);
                // The shard may have caught up before it could see the change.
                self.relieve();
            }
        }
    }

    /// What is going on in a channel, as JSON, and the number of the last message about it. The
    /// caller waits for [`Self::joined`] with the feed before that, so that nothing is lost in
    /// between.
    pub fn activity(&self, channel: &str) -> (Bytes, u64) {
        let (state, number) = self.followed().state(channel);
        (state.to_json(), number)
    }

    /// What the followers on this node know.
    fn followed(&self) -> &Activities {
        let redis = self.redis.as_ref();
        redis.map_or(&self.activities, |redis| &redis.view)
    }

    /// Adds a connection to those that decide the status of its user. `is_hidden` changes whether
    /// others may know the status, if it is there.
    pub async fn enter_status(
        &self,
        user: &Arc<str>,
        connection: Uuid,
        is_hidden: Option<bool>,
    ) -> Result<(), ClientError> {
        let Some(redis) = self.redis.as_ref().filter(|_| self.statuses.is_enabled()) else {
            self.statuses.enter(user, connection, is_hidden, None);
            return Ok(());
        };
        let user_only = std::slice::from_ref(user);
        let elsewhere = match redis.statuses_of(user_only, is_hidden).await {
            Ok(statuses) => statuses.into_iter().next(),
            // The others would see somebody who is to be hidden.
            Err(down) if is_hidden.is_some() => return Err(down.into()),
            Err(_) => None,
        };
        let name = elsewhere.as_ref().map(|status| &*status.status);
        self.statuses.enter(user, connection, None, name);
        if let Some(status) = elsewhere {
            self.statuses.remember_hidden(user, status.hidden);
        }
        Ok(())
    }

    /// What is true about some users, also if it is hidden from others.
    pub async fn statuses(&self, users: &[Arc<str>]) -> Result<Vec<Status>, ClientError> {
        if let Some(redis) = &self.redis {
            return Ok(redis.statuses_of(users, None).await?);
        }
        let statuses = users.iter().map(|user| self.statuses.current(user));
        Ok(statuses.collect())
    }

    /// Decides whether others may know the status of a user, who need not be online.
    pub async fn hide(&self, user: &Arc<str>, is_hidden: bool) -> Result<(), ClientError> {
        match &self.redis {
            Some(redis) => {
                let users = std::slice::from_ref(user);
                redis.statuses_of(users, Some(is_hidden)).await?;
            }
            None => self.statuses.hide(user, is_hidden),
        }
        Ok(())
    }

    /// Returns what the watchers of some users know now, each with the number of the last message.
    /// The shard has to join these in [`Self::watched`] before that, so that nothing is lost in
    /// between.
    pub async fn watch(&self, users: &[Arc<str>]) -> Result<Vec<(Status, u64)>, ClientError> {
        match &self.redis {
            Some(redis) => Ok(try_join_all(users.iter().map(|user| redis.watch(user))).await?),
            None => Ok(users.iter().map(|user| self.statuses.told(user)).collect()),
        }
    }

    /// Says that a shard no longer watches a user.
    pub fn unwatch(&self, user: &str, shard: ShardIndex) {
        let was_last = self.watched.leave(user, shard);
        if was_last && let Some(redis) = &self.redis {
            redis.unwatched(user);
        }
    }

    /// Tells those who follow a feed what changes there, again and again. The node needs this once,
    /// on any thread.
    pub async fn run_feeds(&self) {
        let tell_activity =
            |channel: &str, number, changes: &Changes| self.tell_activity(channel, number, changes);
        let Some(redis) = &self.redis else {
            let tell_status =
                |user: &Arc<str>, number, status: Status| self.tell_status(user, number, &status);
            let come_or_go = |user: &Arc<str>, is_online| self.check_user(user, is_online);
            tokio::join!(
                self.activities.run(tell_activity, || self.admit()),
                self.statuses.run(tell_status, come_or_go, || self.admit()),
            );
            return;
        };
        tokio::join!(
            redis.view.run(tell_activity, || self.admit()),
            // This one tells the other nodes by itself.
            self.activities.run(|_, _, _| {}, || ready(())),
            self.statuses.run(
                |user, _, status| redis.statuses.add(Arc::clone(user), status),
                |_, _| {},
                || redis.up(),
            ),
        );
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

    /// Sends what has changed in a channel to its followers on this node.
    fn tell_activity(&self, channel: &str, number: u64, changes: &Changes) {
        let feed = activity_channel(channel);
        self.channels.with(&feed, |shards| {
            let (push, position) = feed_message(changes.to_json(), number);
            self.send(shards, Broadcast::new(&feed, push, position));
        });
    }

    /// Sends a status to the watchers on this node.
    fn tell_status(&self, user: &str, number: u64, status: &Status) {
        self.watched.with(user, |shards| {
            let (push, position) = feed_message(status::to_json([(user, status)]), number);
            self.send(shards, Broadcast::about(user, push, position));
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

    /// Gives a message to the client with this session on a node. Returns whether there is one.
    pub async fn pass_on(
        &self,
        node: Uuid,
        session: SessionId,
        message: Bytes,
    ) -> Result<bool, ClientError> {
        match &self.redis {
            Some(redis) if node != self.id => {
                Ok(redis.pass_on(self.id, node, session, &message).await?)
            }
            _ => Ok(node == self.id && self.pass_on_here(session, message).await),
        }
    }

    async fn pass_on_here(&self, session: SessionId, message: Bytes) -> bool {
        let Some(shard) = self.shards.get(usize::from(session.shard)) else {
            return false;
        };
        let (sender, answer) = oneshot::channel();
        shard.send(ShardMessage::Request(session, message, sender));
        answer.await.unwrap_or(false)
    }

    /// Makes the publications of the channel reach the shard. Returns the shared name.
    pub fn join(&self, channel: &str, shard: ShardIndex) -> Arc<str> {
        let (name, is_first) = self.channels.join(channel, shard);
        if is_first {
            self.check_occupied(channel);
        }
        name
    }

    /// Waits until the publications of a channel that a shard has joined reach this node.
    pub async fn joined(&self, channel: &str) -> Result<(), ClientError> {
        match &self.redis {
            Some(redis) => Ok(redis.joined(channel).await?),
            None => Ok(()),
        }
    }

    /// Ends what [`Self::join`] started.
    pub fn leave(&self, channel: &str, shard: ShardIndex) {
        let history = self.history_of(channel).filter(|_| self.redis.is_none());
        if let Some(namespace) = history {
            self.memory.keep_position(channel, namespace);
        }
        if !self.channels.leave(channel, shard) {
            return;
        }
        if history.is_some() {
            self.memory.rest(channel);
        }
        if let Some(redis) = &self.redis {
            redis.left(channel);
        }
        self.check_occupied(channel);
    }

    /// Lets the backend learn whether the channel has subscribers, if it wants to.
    fn check_occupied(&self, channel: &str) {
        let namespace = self.config.namespaces.of(channel);
        let Some(namespace) = namespace.filter(|namespace| namespace.webhooks) else {
            return;
        };
        if self.feed(channel).is_some() {
            return;
        }
        if let Some(redis) = &self.redis {
            redis.check_occupied(channel);
            return;
        }
        let subject = Subject::Channel(channel.into());
        let is_there = || self.channels.contains(channel);
        self.events.check(subject, namespace.empty_delay, is_there);
    }

    /// Lets the backend learn that a user has come online or gone offline, if it wants to.
    fn check_user(&self, user: &Arc<str>, is_online: bool) {
        if self.config.statuses.webhooks {
            let user = Subject::User(Arc::clone(user));
            self.events.check(user, Duration::ZERO, || is_online);
        }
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

/// What a feed sends to those who follow it.
fn feed_message(data: Bytes, number: u64) -> (Push, StreamPosition) {
    let publication = Publication {
        data,
        ..Publication::default()
    };
    let position = StreamPosition {
        offset: number,
        ..StreamPosition::default()
    };
    (publication.into(), position)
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

    #[tokio::test(start_paused = true)]
    async fn many_changes_at_once_wait_for_the_shards() {
        const USERS: u32 = 50_000;
        let (node, mut inboxes) = node("[default]", 1);
        for number in 0..USERS {
            let user = Arc::from(number.to_string());
            node.watched.join(&user, 0);
            node.statuses.enter(&user, Uuid::from_u128(1), None, None);
        }
        let telling = Arc::clone(&node);
        tokio::spawn(async move { telling.run_feeds().await });
        let (mut messages, mut told) = (Vec::new(), 0);
        while told < USERS as usize {
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(node.waiting_bytes() < 2 * MAX_WAITING_BYTES);
            inboxes[0].try_receive(&mut messages, usize::MAX);
            assert!(!messages.is_empty());
            told += messages.drain(..).len();
            node.relieve();
        }
    }

    const HISTORY: &str = r#"
        [default]
        history_size = 10
        history_ttl = "1h"
        position_ttl = "2h"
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
