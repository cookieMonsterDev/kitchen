//! Starts and ends the subscriptions of clients.

use std::{rc::Rc, sync::Arc};

use bytes::Bytes;

use super::{Shard, commands::ORDINARY, connection::Connection, subscribers::Kind};
use crate::{
    access::{Extension, Grant, is_over},
    auth::{SubscriptionToken, TokenError},
    codes::{ClientError, Disconnect, Refusal},
    config::{Namespace, PRIVATE_PREFIX, Permission, is_for_user, split},
    protocol::{
        Expiry, Publication, Reply, StreamPosition, SubRefreshRequest, SubscribeRequest,
        SubscribeResult,
    },
};

/// Asks for an error instead of a subscription when the client cannot get what it missed.
const FAIL_WITHOUT_RECOVERY: i64 = 1 << 1;

pub struct Subscription {
    pub channel: Arc<str>,
    /// The place among the subscribers of the channel on this shard.
    place: usize,
    /// What others in the channel see of the client.
    pub info: Bytes,
    pub expire_at: Option<u64>,
    /// Whether the server subscribed the client by itself.
    pub is_server_side: bool,
    is_present: bool,
    /// Whether others are to learn that the client joins and leaves.
    announces_joins: bool,
    /// Whether they learned that it joined.
    has_joined: bool,
}

/// What a subscription has, by the settings of the namespace, the grant and the wishes of the
/// client.
struct Features {
    has_presence: bool,
    announces_joins: bool,
    is_recoverable: bool,
    kind: Kind,
}

impl Features {
    fn new(
        connection: &Connection,
        namespace: &Namespace,
        grant: &Grant,
        request: &SubscribeRequest,
    ) -> Self {
        let overrides = &grant.overrides;
        // The client is about to be a subscriber.
        let may = |permission: Permission| permission.allows(connection.user().is_none(), || true);
        let may_read_history = may(namespace.who_may_read_history());

        let announces_joins = overrides.join_leave.unwrap_or(namespace.join_leave);
        let pushes_joins = overrides
            .force_push_join_leave
            .unwrap_or(namespace.force_push_join_leave);
        let has_history = namespace.has_history();
        let is_recoverable = has_history
            && (overrides.force_recovery.unwrap_or(namespace.force_recovery)
                || (request.recoverable && (namespace.allow_recovery || may_read_history)));
        let force_positioning = overrides
            .force_positioning
            .unwrap_or(namespace.force_positioning);
        let is_positioned = has_history
            && (is_recoverable
                || force_positioning
                || (request.positioned && (namespace.allow_positioning || may_read_history)));
        Self {
            has_presence: overrides.presence.unwrap_or(namespace.presence),
            announces_joins,
            is_recoverable,
            kind: Kind {
                takes_joins: announces_joins
                    && (pushes_joins
                        || (request.join_leave && may(namespace.who_may_read_presence()))),
                is_positioned,
            },
        }
    }
}

impl Connection {
    pub fn is_subscribed(&self, channel: &str) -> bool {
        self.index_of(channel).is_some()
    }

    pub fn channels(&self) -> Vec<Arc<str>> {
        let subscriptions = self.subscriptions.borrow();
        let channels = subscriptions.iter().map(|other| Arc::clone(&other.channel));
        channels.collect()
    }

    /// What others in the channel see of the client, if it is subscribed.
    pub fn channel_info(&self, channel: &str) -> Bytes {
        let info = self.with_subscription(channel, |subscription| subscription.info.clone());
        info.unwrap_or_default()
    }

    /// Finds a subscription in the list.
    fn index_of(&self, channel: &str) -> Option<usize> {
        let subscriptions = self.subscriptions.borrow();
        subscriptions
            .iter()
            .position(|subscription| *subscription.channel == *channel)
    }

    /// Lets `use_it` see or change a subscription, if it still exists.
    pub fn with_subscription<R>(
        &self,
        channel: &str,
        use_it: impl FnOnce(&mut Subscription) -> R,
    ) -> Option<R> {
        let index = self.index_of(channel)?;
        Some(use_it(&mut self.subscriptions.borrow_mut()[index]))
    }
}

impl Shard {
    pub async fn subscribe(
        &self,
        connection: &Rc<Connection>,
        id: u32,
        request: SubscribeRequest,
    ) -> Result<(), Disconnect> {
        let result = async {
            let grant = self.permit_subscription(connection, &request).await?;
            let max_bytes = self.node.config.limits.waiting_bytes.get();
            let result = self.start_subscription(connection, &request, grant, false, max_bytes);
            result.await.map_err(Refusal::from)
        };
        match result.await {
            Ok(result) => {
                connection.reply(&Reply {
                    id,
                    subscribe: Some(result),
                    ..Reply::default()
                });
                self.announce(connection, &request.channel).await;
                Ok(())
            }
            Err(refusal) => connection.refuse(id, refusal),
        }
    }

    /// Checks whether a client may subscribe, in the order that Centrifugo documents.
    async fn permit_subscription(
        &self,
        connection: &Connection,
        request: &SubscribeRequest,
    ) -> Result<Grant, Refusal> {
        let channel = &request.channel;
        let namespace = self.node.namespace(channel)?;
        if request.kind != ORDINARY {
            return Err(ClientError::PERMISSION_DENIED.into());
        }
        let (_, name) = split(channel);
        let regex = namespace.channel_regex.as_ref();
        if request.tags_filter.is_some() || regex.is_some_and(|regex| !regex.is_match(name)) {
            return Err(ClientError::BAD_REQUEST.into());
        }
        if connection.is_subscribed(channel) {
            return Err(ClientError::ALREADY_SUBSCRIBED.into());
        }

        if !request.token.is_empty() {
            let token = self.node.auth.subscription(&request.token).await;
            let token = token.map_err(|error| match error {
                TokenError::Expired => ClientError::TOKEN_EXPIRED,
                TokenError::Invalid => ClientError::PERMISSION_DENIED,
                TokenError::Unavailable => ClientError::INTERNAL,
            })?;
            return Ok(own_grant(connection, channel, token)?);
        }
        if channel.starts_with(PRIVATE_PREFIX) {
            return Err(ClientError::PERMISSION_DENIED.into());
        }
        if namespace.allow_user_limited_channels
            && let Some(is_allowed) = is_for_user(channel, connection.user_name())
        {
            return grant_if(is_allowed);
        }
        if namespace.subscribe_proxy_enabled {
            let caller = connection.caller();
            return self.node.backend.subscribe(&caller, request).await;
        }
        grant_if(connection.may(channel, namespace.who_may_subscribe()))
    }

    /// Subscribes a client, whoever wanted it. The caller then tells the client, and calls
    /// [`Self::announce`]. What the client missed counts as lost when it takes more than
    /// `max_bytes`.
    pub async fn start_subscription(
        &self,
        connection: &Rc<Connection>,
        request: &SubscribeRequest,
        grant: Grant,
        is_server_side: bool,
        max_bytes: usize,
    ) -> Result<SubscribeResult, ClientError> {
        let channel = &*request.channel;
        let namespace = self.node.namespace(channel)?;
        // The server may have subscribed the client while the backend was asked.
        if connection.is_subscribed(channel) {
            return Err(ClientError::ALREADY_SUBSCRIBED);
        }
        if is_over(grant.expire_at) {
            return Err(ClientError::EXPIRED);
        }
        let limit = self.node.config.limits.subscriptions.get();
        if connection.subscriptions.borrow().len() >= limit {
            return Err(ClientError::LIMIT_EXCEEDED);
        }
        let features = Features::new(connection, namespace, &grant, request);
        let place = self.add_subscription(connection, channel, &grant, &features, is_server_side);
        let result = self
            .catch_up(connection, namespace, request, place, &features, max_bytes)
            .await;
        if result.is_err() {
            self.end_subscription(connection, channel).await;
        } else if features.has_presence {
            connection.with_subscription(channel, |subscription| subscription.is_present = true);
            self.update_presence(connection, channel).await;
        }
        if grant.expire_at.is_some() {
            self.schedule_expiry(connection);
        }
        let expiry = self.expiry(
            grant.expire_at,
            namespace.sub_refresh_proxy_enabled || is_server_side,
        );
        result.map(|result| SubscribeResult {
            expires: expiry.expires,
            ttl: expiry.ttl,
            data: grant.data,
            ..result
        })
    }

    fn add_subscription(
        &self,
        connection: &Rc<Connection>,
        channel: &str,
        grant: &Grant,
        features: &Features,
        is_server_side: bool,
    ) -> usize {
        let mut channels = self.channels.borrow_mut();
        let name = channels.name(channel);
        let name = name.unwrap_or_else(|| self.node.join(channel, self.index));
        let place = channels.add(&name, connection, features.kind);
        self.stats.subscriptions.add(1);
        connection.subscriptions.borrow_mut().push(Subscription {
            channel: name,
            place,
            info: grant.info.clone(),
            expire_at: grant.expire_at,
            is_server_side,
            is_present: false,
            announces_joins: features.announces_joins,
            has_joined: false,
        });
        place
    }

    /// Finds out where the channel is and what the client missed.
    async fn catch_up(
        &self,
        connection: &Connection,
        namespace: &Namespace,
        request: &SubscribeRequest,
        place: usize,
        features: &Features,
        max_bytes: usize,
    ) -> Result<SubscribeResult, ClientError> {
        if !features.kind.is_positioned {
            return Ok(SubscribeResult::default());
        }
        let is_recovering = request.recover && features.is_recoverable;
        let since = is_recovering.then(|| StreamPosition {
            offset: request.offset,
            epoch: request.epoch.clone(),
        });
        let recovery = self
            .node
            .recover(&request.channel, namespace, since.as_ref(), max_bytes);
        let recovery = recovery.await?;
        if is_recovering {
            if recovery.is_complete {
                self.stats.recovered.add(1);
            } else {
                self.stats.not_recovered.add(1);
                if request.flag & FAIL_WITHOUT_RECOVERY != 0 {
                    return Err(ClientError::UNRECOVERABLE_POSITION);
                }
            }
        }
        let position = recovery.position;
        let subscriber = (connection.wire, place);
        let mut channels = self.channels.borrow_mut();
        let outdated = channels.set_position(
            &request.channel,
            subscriber,
            position.offset,
            &position.epoch,
        );
        drop(channels);
        self.resynchronize(&request.channel, &outdated);
        Ok(SubscribeResult {
            recoverable: features.is_recoverable,
            positioned: true,
            epoch: position.epoch,
            // Clients move on from here with each publication.
            offset: before(&recovery.publications).unwrap_or(position.offset),
            recovered: recovery.is_complete,
            was_recovering: is_recovering,
            publications: recovery.publications,
            ..SubscribeResult::default()
        })
    }

    /// Tells the others in the channel that a client has joined, if they are to know it.
    pub async fn announce(&self, connection: &Connection, channel: &str) {
        let info = connection.with_subscription(channel, |subscription| {
            subscription.has_joined = subscription.announces_joins;
            subscription.has_joined.then(|| subscription.info.clone())
        });
        if let Some(info) = info.flatten() {
            self.node
                .announce_join(channel, connection.info(info))
                .await;
        }
    }

    /// Lets others see the current information about a client in the presence of the channel, if it
    /// is there.
    pub async fn update_presence(&self, connection: &Connection, channel: &str) {
        let info = connection.with_subscription(channel, |subscription| {
            subscription.is_present.then(|| subscription.info.clone())
        });
        if let Some(info) = info.flatten() {
            let _ = self.node.enter(channel, &connection.info(info)).await;
        }
    }

    /// Gives a subscription more time.
    pub async fn extend_subscription(
        &self,
        connection: &Connection,
        channel: &str,
        extension: Extension,
    ) {
        let has_new_info = connection.with_subscription(channel, |subscription| {
            subscription.expire_at = extension.expire_at;
            let info = extension.info.filter(|info| *info != subscription.info);
            info.map(|info| subscription.info = info).is_some()
        });
        if has_new_info == Some(true) {
            self.update_presence(connection, channel).await;
        }
        self.schedule_expiry(connection);
    }

    /// Ends a subscription, if there is one, without telling the client.
    pub async fn end_subscription(&self, connection: &Connection, channel: &str) {
        if let Some(index) = connection.index_of(channel) {
            let subscription = connection.subscriptions.borrow_mut().swap_remove(index);
            self.remove_subscriber(connection, &subscription);
            self.leave(connection, subscription).await;
        }
    }

    pub fn remove_subscriber(&self, connection: &Connection, subscription: &Subscription) {
        self.stats.subscriptions.subtract(1);
        let channel = &subscription.channel;
        let mut channels = self.channels.borrow_mut();
        if channels.remove(channel, connection.wire, subscription.place) {
            self.node.leave(channel, self.index);
        }
    }

    /// Removes a client from the presence of a channel, and tells the others there.
    pub async fn leave(&self, connection: &Connection, subscription: Subscription) {
        let channel = &subscription.channel;
        if subscription.is_present {
            let _ = self.node.exit(channel, &connection.id.to_string()).await;
        }
        if subscription.has_joined {
            let info = connection.info(subscription.info);
            self.node.announce_leave(channel, info).await;
        }
    }

    pub async fn refresh_subscription(
        &self,
        connection: &Connection,
        request: &SubRefreshRequest,
    ) -> Result<Expiry, Refusal> {
        let channel = &request.channel;
        if !connection.is_subscribed(channel) {
            return Err(ClientError::PERMISSION_DENIED.into());
        }
        if request.token.is_empty() {
            return Err(Disconnect::BAD_REQUEST.into());
        }
        let token = self.node.auth.subscription(&request.token).await;
        let token = token.map_err(|error| match error {
            TokenError::Expired => Disconnect::SUBSCRIPTION_EXPIRED.into(),
            TokenError::Invalid => Disconnect::INVALID_TOKEN.into(),
            TokenError::Unavailable => Refusal::from(ClientError::INTERNAL),
        })?;
        let grant = own_grant(connection, channel, token)?;
        if is_over(grant.expire_at) {
            return Err(Disconnect::SUBSCRIPTION_EXPIRED.into());
        }
        let extension = Extension {
            expire_at: grant.expire_at,
            info: Some(grant.info),
            meta: None,
        };
        self.extend_subscription(connection, channel, extension)
            .await;
        Ok(self.expiry(grant.expire_at, false))
    }
}

/// What a token allows, if it is for this client and channel.
fn own_grant(
    connection: &Connection,
    channel: &str,
    token: SubscriptionToken,
) -> Result<Grant, Disconnect> {
    if token.channel != channel || token.user != connection.user_name() {
        return Err(Disconnect::INVALID_TOKEN);
    }
    Ok(token.grant)
}

fn grant_if(is_allowed: bool) -> Result<Grant, Refusal> {
    if is_allowed {
        Ok(Grant::default())
    } else {
        Err(ClientError::PERMISSION_DENIED.into())
    }
}

/// The position in front of the first publication.
fn before(publications: &[Publication]) -> Option<u64> {
    publications.first().map(|first| first.offset - 1)
}
