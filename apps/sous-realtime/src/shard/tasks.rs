//! What the server does to connections by itself: orders of the backend, and expiry.

use std::{mem, rc::Rc, sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};

use super::{
    Shard,
    commands::{Job, Task},
    connection::Connection,
};
use crate::{
    access::{Extension, Grant, unix_seconds},
    backend::Renewal,
    codes::{Disconnect, Unsubscribe},
    node::{Control, Order},
    protocol::{
        Expiry, Push, StreamPosition, SubscribePush, SubscribeRequest, SubscribeResult,
        UnsubscribePush,
    },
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
        for place in &*self.entering.borrow() {
            if let Some(connection) = connections.get(*place) {
                // They find out themselves whether it is for them.
                connection.add_task(Task::Control(Arc::clone(control)));
            }
        }
        let pass_on = |connection: &Rc<Connection>| match &control.order {
            Order::Disconnect { reason, .. } => connection.close(reason),
            order => {
                if let Order::Unsubscribe { channel } = order {
                    // The rest waits for its turn, but what is published from now on must not reach
                    // the client any more.
                    self.silence_subscription(connection, channel);
                }
                connection.add_task(Task::Control(Arc::clone(control)));
            }
        };
        if control.target.user.is_empty() {
            // Anonymous connections have nothing by which they could be found faster.
            let all = connections.iter().map(|(_, connection)| connection);
            return all
                .filter(|connection| self.is_for(control, connection))
                .for_each(pass_on);
        }
        let users = self.users.borrow();
        let places = users.get(&*control.target.user).into_iter().flatten();
        places
            .filter_map(|place| connections.get(*place))
            .filter(|connection| self.is_for(control, connection))
            .for_each(pass_on);
    }

    fn is_for(&self, control: &Control, connection: &Connection) -> bool {
        let target = &control.target;
        let session = || connection.session_id(self.index).map(|id| id.to_string());
        let stays = match &control.order {
            Order::Disconnect { except, .. } => except.contains(&connection.id.to_string()),
            _ => false,
        };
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
            && !stays
    }

    /// Looks for something in the orders for a connection that wait for their turn.
    fn find_order<R>(
        &self,
        connection: &Connection,
        find: impl Fn(&Order) -> Option<R>,
    ) -> Option<R> {
        connection.find_task(|task| match task {
            Task::Control(control) if self.is_for(control, connection) => find(&control.order),
            _ => None,
        })
    }

    /// Whether the backend has ended the subscription to the channel already.
    pub fn is_to_leave(&self, connection: &Connection, channel: &str) -> bool {
        let order = self.find_order(connection, |order| match order {
            Order::Unsubscribe { channel: left } if left == channel => Some(()),
            _ => None,
        });
        order.is_some()
    }

    /// Why the backend has disconnected the client already, if it has.
    pub fn is_to_go(&self, connection: &Connection) -> Option<Disconnect> {
        self.find_order(connection, |order| match order {
            Order::Disconnect { reason, .. } => Some(reason.clone()),
            _ => None,
        })
    }

    /// Lets clients begin anew whose position in the channel is no longer valid.
    pub fn resynchronize(&self, channel: &str, connections: &[Rc<Connection>]) {
        for connection in connections {
            connection.add_task(Task::Resynchronize(channel.into()));
        }
    }

    pub fn perform(self: &Rc<Self>, connection: &Rc<Connection>, task: Task) -> Job {
        let (shard, connection) = (Rc::clone(self), Rc::clone(connection));
        Box::pin(async move {
            match task {
                Task::Control(control) if !shard.is_for(&control, &connection) => Ok(()),
                Task::Control(control) => shard.obey(&connection, &control.order).await,
                Task::Resynchronize(channel) => shard.begin_anew(&connection, &channel).await,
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
                    .await
            }
            Order::Unsubscribe { channel } => {
                self.end_and_tell(connection, channel, &Unsubscribe::SERVER)
                    .await;
                Ok(())
            }
            Order::Disconnect { reason, .. } => Err(reason.clone()),
            Order::Refresh(extension) => {
                let extended = self.extend_connection(connection, extension.clone());
                // It does not say whether the user is hidden, so nothing can fail.
                let _ = extended.await;
                connection.push(Push {
                    refresh: Some(expiry(extension.expire_at, connection.renewer())),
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
    ) -> Result<(), Disconnect> {
        let position = since.cloned().unwrap_or_default();
        let request = SubscribeRequest {
            channel: channel.to_owned(),
            recover: since.is_some(),
            offset: position.offset,
            epoch: position.epoch,
            ..SubscribeRequest::default()
        };
        let max_bytes = self.node.config.limits.waiting_bytes.get();
        let result = self.start_subscription(connection, &request, grant.clone(), true, max_bytes);
        let Ok(mut result) = result.await else {
            return Ok(());
        };
        // Each of them comes in a message of its own. A client that cannot have had the time to read
        // them must not count as too slow.
        let sizes = result
            .publications
            .iter()
            .map(|publication| publication.size() + channel.len() + PUSH_BYTES);
        let is_too_much = sizes.sum::<usize>() > max_bytes;
        let has_lost = result.was_recovering && (!result.recovered || is_too_much);
        let publications = mem::take(&mut result.publications);
        connection.push_subscribe(channel, result);
        if has_lost {
            // The client could not tell from the news about the subscription that messages are missing.
            self.begin_anew(connection, channel).await?;
        } else {
            for publication in publications {
                connection.push(Push {
                    channel: channel.to_owned(),
                    ..publication.into()
                });
            }
            self.open_subscription(connection, channel);
        }
        self.announce(connection, channel).await;
        Ok(())
    }

    /// Tells a client that it has missed something in a channel, and lets it go on from now on. It
    /// subscribes again, and learns whether it can recover. It cannot do that where the server has
    /// subscribed it, so there the server does. If that fails, the client has to connect again.
    async fn begin_anew(&self, connection: &Connection, channel: &str) -> Result<(), Disconnect> {
        let reason = &Unsubscribe::INSUFFICIENT_STATE;
        if !connection.is_server_side(channel) {
            self.end_and_tell(connection, channel, reason).await;
            return Ok(());
        }
        // The client learns nothing before this has worked. Otherwise it would forget its position,
        // and could not recover what is still there when it comes back.
        let result = self.restart_subscription(connection, channel).await;
        let result = result.map_err(|_| Disconnect::INSUFFICIENT_STATE)?;
        let Some(result) = result else {
            return Ok(());
        };
        connection.push_unsubscribe(channel, reason);
        connection.push_subscribe(channel, result);
        if self.try_open_subscription(connection, channel) {
            Ok(())
        } else {
            // Once more could go on without an end.
            Err(Disconnect::INSUFFICIENT_STATE)
        }
    }

    /// Ends a subscription, if there is one, and tells the client why.
    async fn end_and_tell(&self, connection: &Connection, channel: &str, reason: &Unsubscribe) {
        if !connection.is_subscribed(channel) {
            return;
        }
        self.end_subscription(connection, channel).await;
        // With another reason, the client would subscribe again to what the backend has ended.
        let reason = if self.is_to_leave(connection, channel) {
            &Unsubscribe::SERVER
        } else {
            reason
        };
        connection.push_unsubscribe(channel, reason);
        self.end_bound_feed(connection, channel, reason).await;
    }

    /// Sets the timer for whatever of the connection expires first.
    pub fn schedule_expiry(&self, connection: &Connection) {
        let now = unix_seconds();
        let identity = connection.identity.get();
        let own = identity.and_then(|identity| identity.expire_at.get());
        let own = own.map(|time| connection.renewer().check_time(time));
        let subscriptions = connection.subscriptions.borrow();
        let subscriptions = subscriptions.iter().filter_map(|subscription| {
            let expire_at = subscription.expire_at?;
            Some(subscription.renewer.check_time(expire_at))
        });
        if let Some(next) = own.into_iter().chain(subscriptions).min() {
            let after = Duration::from_secs(next.saturating_sub(now));
            self.set_expiry_timer(connection, after);
        }
    }

    async fn check_expiry(&self, connection: &Connection) -> Result<(), Disconnect> {
        let now = unix_seconds();
        let renewer = connection.renewer();
        let identity = connection.identity.get();
        let own = identity.and_then(|identity| identity.expire_at.get());
        if own.is_some_and(|time| renewer.check_time(time) <= now) {
            if renewer != Renewer::Backend {
                return Err(Disconnect::EXPIRED);
            }
            let renewal = self.node.backend.refresh(&connection.caller()).await;
            let extension = extension(renewal).ok_or(Disconnect::EXPIRED)?;
            let extended = self.extend_connection(connection, extension).await;
            if extended.is_err()
                && let Some(identity) = connection.identity.get()
            {
                identity.expire_at.set(Some(unix_seconds() + RESPITE));
            }
        }

        let due: Vec<_> = {
            let subscriptions = connection.subscriptions.borrow();
            let due = subscriptions.iter().filter_map(|subscription| {
                let expire_at = subscription.expire_at?;
                let renewer = subscription.renewer;
                let is_due = renewer.check_time(expire_at) <= now;
                is_due.then(|| (Arc::clone(&subscription.channel), renewer))
            });
            due.collect()
        };
        // The client is not heard before the backend has answered, so several questions go out at
        // once.
        let caller = connection.caller();
        let extensions = due.into_iter().map(async |(channel, renewer)| {
            let renewal = if renewer == Renewer::Backend {
                let backend = &self.node.backend;
                backend.refresh_subscription(&caller, &channel).await
            } else {
                Renewal::Over
            };
            (channel, extension(renewal))
        });
        let extensions = stream::iter(extensions).buffered(MAX_QUESTIONS_AT_ONCE);
        for (channel, extension) in extensions.collect::<Vec<_>>().await {
            if let Some(extension) = extension {
                self.extend_subscription(connection, &channel, extension)
                    .await;
            } else if connection.is_server_side(&channel) && !self.is_to_leave(connection, &channel)
            {
                // The client cannot subscribe to it again, so it has to connect again.
                return Err(Disconnect::SUBSCRIPTION_EXPIRED);
            } else {
                self.end_and_tell(connection, &channel, &Unsubscribe::EXPIRED)
                    .await;
            }
        }
        self.schedule_expiry(connection);
        Ok(())
    }
}

impl Connection {
    fn renewer(&self) -> Renewer {
        let identity = self.identity.get();
        identity.map_or(Renewer::Nobody, |identity| identity.renewer.get())
    }

    /// Whether the server has subscribed the client to the channel.
    fn is_server_side(&self, channel: &str) -> bool {
        self.with_subscription(channel, |subscription| subscription.is_server_side) == Some(true)
    }

    /// Tells the client that the server has subscribed it, and where it is in the channel.
    fn push_subscribe(&self, channel: &str, result: SubscribeResult) {
        self.push(Push {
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
    }

    /// Tells the client that a subscription has ended.
    pub fn push_unsubscribe(&self, channel: &str, reason: &Unsubscribe) {
        self.push(Push {
            channel: channel.to_owned(),
            unsubscribe: Some(UnsubscribePush {
                code: reason.code,
                reason: reason.reason.to_owned(),
            }),
            ..Push::default()
        });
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

/// Who can give more time to a connection or a subscription.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Renewer {
    /// It is asked once the time is over.
    Backend,
    /// It brings a new token.
    Client,
    /// What has ended has to start again, and whoever allowed it decides again.
    Nobody,
}

impl Renewer {
    pub fn new(is_backend_asked: bool, has_token: bool) -> Self {
        if is_backend_asked {
            Self::Backend
        } else if has_token {
            Self::Client
        } else {
            Self::Nobody
        }
    }

    /// When something that expires needs attention. Only a client gets time to renew it.
    fn check_time(self, expire_at: u64) -> u64 {
        match self {
            Self::Client => expire_at.saturating_add(GRACE),
            Self::Backend | Self::Nobody => expire_at,
        }
    }
}

/// What a client is told about the time that is left. SDKs give up when they are to renew something
/// without a token, so they only learn about it when they have one.
pub fn expiry(expire_at: Option<u64>, renewer: Renewer) -> Expiry {
    let Some(expire_at) = expire_at.filter(|_| renewer == Renewer::Client) else {
        return Expiry::default();
    };
    let left = expire_at.saturating_sub(unix_seconds());
    Expiry {
        expires: true,
        // SDKs expect at least a second.
        ttl: u32::try_from(left.max(1)).unwrap_or(u32::MAX),
    }
}
