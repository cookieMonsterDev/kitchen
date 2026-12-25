//! What the server does to connections by itself: orders of the backend, and expiry.

use std::{rc::Rc, sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};

use super::{
    Shard,
    commands::{Job, Task},
    connection::Connection,
    subscribe::Subscription,
};
use crate::{
    access::{Extension, Grant, unix_seconds},
    backend::Renewal,
    codes::{Disconnect, Unsubscribe},
    node::{Control, Order},
    protocol::{Expiry, Push, StreamPosition, SubscribePush, SubscribeRequest, UnsubscribePush},
};

/// Seconds after which what has expired ends. Clients refresh it only when the time is over.
const GRACE: u64 = 25;

/// Seconds that a connection or a subscription gets when the backend could not say whether it may
/// have more. A backend that is down does not end what it has allowed.
const RESPITE: u64 = 60;

/// Questions about the subscriptions of one connection that wait for the backend at the same time.
/// With more, one client could use up what the backend is asked at once, and others would wait.
const MAX_QUESTIONS_AT_ONCE: usize = 8;

/// What a message with a publication has at most besides the name of the channel and
/// [`Publication::size`](crate::protocol::Publication::size). Most of it is the names of the fields in JSON.
const PUSH_BYTES: usize = 120;

impl Shard {
    /// Passes an order on to the connections that it is for.
    pub fn control(&self, control: &Arc<Control>) {
        let connections = self.connections.borrow();
        let is_target = |connection: &Rc<Connection>| {
            let target = &control.target;
            let session = || connection.session_id(self.index).map(|id| id.to_string());
            connection.user_name() == target.user
                && connection.identity.get().is_some()
                && target
                    .client
                    .as_ref()
                    .is_none_or(|id| *id == connection.id.to_string())
                && target
                    .session
                    .as_ref()
                    .is_none_or(|id| Some(id) == session().as_ref())
        };
        let pass_on = |connection: &Rc<Connection>| match &control.order {
            Order::Disconnect { reason, except } => {
                if !except.contains(&connection.id.to_string()) {
                    connection.close(reason);
                }
            }
            _ => connection.add_task(Task::Control(Arc::clone(control))),
        };
        if control.target.user.is_empty() {
            // Anonymous connections have nothing by which they could be found faster.
            let all = connections.iter().map(|(_, connection)| connection);
            return all
                .filter(|connection| is_target(connection))
                .for_each(pass_on);
        }
        let users = self.users.borrow();
        let places = users.get(&*control.target.user).into_iter().flatten();
        places
            .filter_map(|place| connections.get(*place))
            .filter(|connection| is_target(connection))
            .for_each(pass_on);
    }

    /// Ends the subscriptions of clients whose position in the channel is no longer valid. They
    /// subscribe again, and learn whether they can recover.
    pub fn resynchronize(&self, channel: &str, connections: &[Rc<Connection>]) {
        for connection in connections {
            let task = Task::Unsubscribe(channel.into(), Unsubscribe::INSUFFICIENT_STATE);
            connection.add_task(task);
        }
    }

    pub fn perform(self: &Rc<Self>, connection: &Rc<Connection>, task: Task) -> Job {
        let (shard, connection) = (Rc::clone(self), Rc::clone(connection));
        Box::pin(async move {
            match task {
                Task::Control(control) => shard.obey(&connection, &control.order).await,
                Task::Unsubscribe(channel, reason) => {
                    shard
                        .unsubscribe_client(&connection, &channel, &reason)
                        .await
                }
                Task::CheckExpiry => shard.check_expiry(&connection).await,
            }
        })
    }

    async fn obey(&self, connection: &Rc<Connection>, order: &Order) -> Result<(), Disconnect> {
        match order {
            Order::Subscribe {
                channel,
                grant,
                since,
            } => {
                self.subscribe_client(connection, channel, grant, since.as_ref())
                    .await;
                Ok(())
            }
            Order::Unsubscribe { channel, reason } => {
                self.unsubscribe_client(connection, channel, reason).await
            }
            Order::Disconnect { reason, .. } => Err(reason.clone()),
            Order::Refresh(extension) => {
                self.extend_connection(connection, extension.clone()).await;
                connection.push(Push {
                    refresh: Some(self.expiry(extension.expire_at, self.node.backend.refreshes())),
                    ..Push::default()
                });
                Ok(())
            }
        }
    }

    /// Subscribes a client by order of the backend. Nobody waits for the result, so a client that
    /// is already subscribed, or has too many subscriptions, stays as it is.
    async fn subscribe_client(
        &self,
        connection: &Rc<Connection>,
        channel: &str,
        grant: &Grant,
        since: Option<&StreamPosition>,
    ) {
        let position = since.cloned().unwrap_or_default();
        let request = SubscribeRequest {
            channel: channel.to_owned(),
            recoverable: since.is_some(),
            recover: since.is_some(),
            offset: position.offset,
            epoch: position.epoch,
            ..SubscribeRequest::default()
        };
        let max_bytes = self.node.config.limits.waiting_bytes.get();
        let result = self.start_subscription(connection, &request, grant.clone(), true, max_bytes);
        let Ok(result) = result.await else {
            return;
        };
        // Each of them comes in a message of its own. A client that cannot have had the time to read
        // them must not count as too slow.
        let sizes = result
            .publications
            .iter()
            .map(|publication| publication.size() + channel.len() + PUSH_BYTES);
        let is_too_much = sizes.sum::<usize>() > max_bytes;
        let has_lost = result.was_recovering && (!result.recovered || is_too_much);
        connection.push(Push {
            channel: channel.to_owned(),
            subscribe: Some(SubscribePush {
                recoverable: result.recoverable,
                epoch: result.epoch,
                offset: result.offset,
                positioned: result.positioned,
                data: result.data,
            }),
            ..Push::default()
        });
        if has_lost {
            // The client could not tell from the news about the subscription that messages are missing.
            let reason = &Unsubscribe::INSUFFICIENT_STATE;
            return self.end_and_tell(connection, channel, reason).await;
        }
        for publication in result.publications {
            connection.push(Push {
                channel: channel.to_owned(),
                ..publication.into()
            });
        }
        self.announce(connection, channel).await;
    }

    /// Ends a subscription and tells the client why. A client cannot subscribe again to what the
    /// server had chosen, so there it has to connect again when it is to recover.
    async fn unsubscribe_client(
        &self,
        connection: &Connection,
        channel: &str,
        reason: &Unsubscribe,
    ) -> Result<(), Disconnect> {
        let is_server_side =
            connection.with_subscription(channel, |subscription| subscription.is_server_side);
        let Some(is_server_side) = is_server_side else {
            return Ok(());
        };
        if is_server_side && *reason == Unsubscribe::INSUFFICIENT_STATE {
            return Err(Disconnect::INSUFFICIENT_STATE);
        }
        if is_server_side && *reason == Unsubscribe::EXPIRED {
            return Err(Disconnect::SUBSCRIPTION_EXPIRED);
        }
        self.end_and_tell(connection, channel, reason).await;
        Ok(())
    }

    async fn end_and_tell(&self, connection: &Connection, channel: &str, reason: &Unsubscribe) {
        self.end_subscription(connection, channel).await;
        connection.push(Push {
            channel: channel.to_owned(),
            unsubscribe: Some(UnsubscribePush {
                code: reason.code,
                reason: reason.reason.to_owned(),
            }),
            ..Push::default()
        });
    }

    /// What a client is told about the time that is left. It has nothing to do when the server
    /// refreshes by itself.
    pub fn expiry(&self, expire_at: Option<u64>, is_refreshed_by_server: bool) -> Expiry {
        let Some(expire_at) = expire_at.filter(|_| !is_refreshed_by_server) else {
            return Expiry::default();
        };
        let left = expire_at.saturating_sub(unix_seconds());
        Expiry {
            expires: true,
            // SDKs expect at least a second.
            ttl: u32::try_from(left.max(1)).unwrap_or(u32::MAX),
        }
    }

    /// Sets the timer for whatever of the connection expires first.
    pub fn schedule_expiry(&self, connection: &Connection) {
        let now = unix_seconds();
        let identity = connection.identity.get();
        let own = identity.and_then(|identity| identity.expire_at.get());
        let own = own.map(|time| check_time(time, self.node.backend.refreshes()));
        let subscriptions = connection.subscriptions.borrow();
        let subscriptions = subscriptions.iter().filter_map(|subscription| {
            let expire_at = subscription.expire_at?;
            Some(check_time(expire_at, self.asks_backend(subscription)))
        });
        if let Some(next) = own.into_iter().chain(subscriptions).min() {
            let after = Duration::from_secs(next.saturating_sub(now));
            self.set_expiry_timer(connection, after);
        }
    }

    fn asks_backend(&self, subscription: &Subscription) -> bool {
        let namespace = self.node.namespace(&subscription.channel);
        namespace.is_ok_and(|namespace| namespace.backend_renews_subscriptions)
    }

    async fn check_expiry(&self, connection: &Connection) -> Result<(), Disconnect> {
        let now = unix_seconds();
        let is_asked = self.node.backend.refreshes();
        let identity = connection.identity.get();
        let own = identity.and_then(|identity| identity.expire_at.get());
        if own.is_some_and(|time| check_time(time, is_asked) <= now) {
            if !is_asked {
                return Err(Disconnect::EXPIRED);
            }
            let renewal = self.node.backend.refresh(&connection.caller()).await;
            let extension = extension(renewal).ok_or(Disconnect::EXPIRED)?;
            self.extend_connection(connection, extension).await;
        }

        let due: Vec<_> = {
            let subscriptions = connection.subscriptions.borrow();
            let due = subscriptions.iter().filter_map(|subscription| {
                let expire_at = subscription.expire_at?;
                let is_asked = self.asks_backend(subscription);
                let is_due = check_time(expire_at, is_asked) <= now;
                is_due.then(|| (Arc::clone(&subscription.channel), is_asked))
            });
            due.collect()
        };
        // The client is not heard before the backend has answered, so several questions go out at
        // once.
        let caller = connection.caller();
        let extensions = due.into_iter().map(async |(channel, is_asked)| {
            let renewal = match is_asked {
                true => {
                    self.node
                        .backend
                        .refresh_subscription(&caller, &channel)
                        .await
                }
                false => Renewal::Over,
            };
            (channel, extension(renewal))
        });
        let extensions = stream::iter(extensions).buffered(MAX_QUESTIONS_AT_ONCE);
        for (channel, extension) in extensions.collect::<Vec<_>>().await {
            if let Some(extension) = extension {
                self.extend_subscription(connection, &channel, extension)
                    .await;
            } else {
                self.unsubscribe_client(connection, &channel, &Unsubscribe::EXPIRED)
                    .await?;
            }
        }
        self.schedule_expiry(connection);
        Ok(())
    }
}

/// What the answer of the backend gives, or `None` when that is nothing.
fn extension(renewal: Renewal) -> Option<Extension> {
    match renewal {
        Renewal::Extended(extension) => Some(extension),
        Renewal::Over => None,
        Renewal::Unknown => Some(Extension {
            expire_at: Some(unix_seconds() + RESPITE),
            ..Extension::default()
        }),
    }
}

/// When something that expires needs attention: the backend is asked at once, but a client gets
/// time to refresh it.
fn check_time(expire_at: u64, is_asked: bool) -> u64 {
    if is_asked {
        expire_at
    } else {
        expire_at.saturating_add(GRACE)
    }
}
