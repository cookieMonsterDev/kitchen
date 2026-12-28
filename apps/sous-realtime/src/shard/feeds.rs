//! Lets clients say what they do in a channel and which status they have, and follow that of others.

use std::{collections::BTreeSet, rc::Rc, sync::Arc, time::Duration};

use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::{RawValue, to_raw_value};

use super::{
    Shard,
    connection::Connection,
    subscribe::Subscription,
    subscribers::{Interest, SubscriberKey},
};
use crate::{
    access::{Grant, payload},
    codes::{ClientError, Refusal},
    config::{ActivityKind, Namespace},
    node::{Actor, Entry, STATUS_CHANNEL, status_json},
    protocol::{RpcRequest, SubscribeRequest},
};

/// What only some subscriptions have. The channel decides which of these it can be.
pub enum Extra {
    /// The kinds of activity that the client has used, each with the time from which it is not
    /// ahead of its interval, in nanoseconds since the node started.
    Used(Vec<(Arc<str>, u64)>),
    /// The feed lasts only as long as the subscription to the channel that it is about.
    Bound,
    /// It is about these users, each with the place among their watchers on this shard.
    Watched(Vec<(Arc<str>, usize)>),
}

/// The interest of those who follow or watch. They get every message after the state that they know.
pub const FEED_READER: Interest = Interest {
    takes_joins: false,
    is_positioned: true,
};

#[derive(Deserialize)]
struct SetActivity {
    channel: String,
    kind: String,
    data: Option<Box<RawValue>>,
}

/// What a client has to know to renew an activity in time, and not too often.
#[derive(Serialize)]
struct ActivityTimes {
    lifetime_ms: u64,
    min_interval_ms: u64,
}

#[derive(Deserialize)]
struct ClearActivity {
    channel: String,
    kind: String,
}

#[derive(Deserialize)]
struct SetStatus {
    status: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Watch {
    ids: Option<Vec<String>>,
}

impl Shard {
    /// Calls a method that the server has itself. `None` when it is one of the backend.
    pub fn call_own_method(
        &self,
        connection: &Connection,
        request: &RpcRequest,
    ) -> Option<Result<Bytes, Refusal>> {
        let has_activity = || self.node.config.namespaces.have_activity();
        let result = match request.method.split_once(':')? {
            ("activity", method) if has_activity() => match method {
                "set" => self.set_activity(connection, &request.data),
                "clear" => self.clear_activity(connection, &request.data),
                _ => Err(ClientError::METHOD_NOT_FOUND),
            },
            ("status", method) if self.node.statuses.is_enabled() => match method {
                "set" => self.set_status(connection, &request.data),
                _ => Err(ClientError::METHOD_NOT_FOUND),
            },
            _ => return None,
        };
        Some(result.map_err(Refusal::from))
    }

    fn set_activity(&self, connection: &Connection, request: &[u8]) -> Result<Bytes, ClientError> {
        let request: SetActivity = read(request)?;
        let namespace = self.node.namespace(&request.channel)?;
        let kind = namespace.activity.get(&request.kind);
        let kind = kind.ok_or(ClientError::NOT_AVAILABLE)?;
        let data = payload(request.data, None).map_err(|_| ClientError::BAD_REQUEST)?;
        let now = self.node.nanos();
        let chan_info = connection.with_subscription(&request.channel, |subscription| {
            if !connection.may_act(subscription, kind) {
                return Err(ClientError::PERMISSION_DENIED);
            }
            if data.len() > kind.max_data_bytes {
                return Err(ClientError::LIMIT_EXCEEDED);
            }
            let extra = &mut subscription.extra;
            if !count(extra, &request.kind, now, kind.min_interval) {
                return Err(ClientError::TOO_MANY_REQUESTS);
            }
            Ok(subscription.info.clone())
        });
        let chan_info = chan_info.ok_or(ClientError::PERMISSION_DENIED)??;
        let conn_info = connection.conn_info();
        let entry = Entry::new(connection.actor(), &conn_info, &chan_info, &data);
        let channel = &request.channel;
        let set = (&*request.kind, kind);
        self.node.activities.set(channel, set, connection.id, entry);
        Ok(json(&ActivityTimes {
            lifetime_ms: kind.lifetime.as_millis() as u64,
            min_interval_ms: kind.min_interval.as_millis() as u64,
        }))
    }

    fn clear_activity(
        &self,
        connection: &Connection,
        request: &[u8],
    ) -> Result<Bytes, ClientError> {
        let ClearActivity { channel, kind } = read(request)?;
        let namespace = self.node.namespace(&channel)?;
        if !namespace.activity.contains_key(&kind) {
            return Err(ClientError::NOT_AVAILABLE);
        }
        // There is nothing to end for a client that is not subscribed.
        let (actor, id) = (connection.actor(), connection.id);
        self.node
            .activities
            .clear(&channel, Some(&kind), &actor, id);
        Ok(Bytes::from_static(b"{}"))
    }

    /// Ends what the client does in the channel of a subscription that has ended.
    pub fn end_activities(&self, connection: &Connection, subscription: &Subscription) {
        if matches!(subscription.extra.as_deref(), Some(Extra::Used(_))) {
            let channel = &subscription.channel;
            let (actor, id) = (connection.actor(), connection.id);
            self.node.activities.clear(channel, None, &actor, id);
        }
    }

    /// Ends what the client does in the channel although it no longer may.
    pub fn end_forbidden_activities(
        &self,
        connection: &Connection,
        channel: &str,
        namespace: &Namespace,
    ) {
        for (name, kind) in &namespace.activity {
            let is_forbidden = connection.with_subscription(channel, |subscription| {
                matches!(subscription.extra.as_deref(), Some(Extra::Used(_)))
                    && !connection.may_act(subscription, kind)
            });
            if is_forbidden == Some(true) {
                let (actor, id) = (connection.actor(), connection.id);
                self.node.activities.clear(channel, Some(name), &actor, id);
            }
        }
    }

    fn set_status(&self, connection: &Connection, request: &[u8]) -> Result<Bytes, ClientError> {
        let SetStatus { status } = read(request)?;
        let user = connection.user().ok_or(ClientError::PERMISSION_DENIED)?;
        if !self.node.statuses.set(&user.name, connection.id, &status) {
            return Err(ClientError::NOT_AVAILABLE);
        }
        Ok(Bytes::from_static(b"{}"))
    }

    /// Lets a client that has just subscribed to the feed of the channel have its messages, and
    /// returns what goes on there.
    pub async fn follow_activity(
        &self,
        feed: &str,
        subscriber: SubscriberKey,
        channel: &str,
    ) -> Result<Bytes, ClientError> {
        self.node.joined(feed).await?;
        let (state, number) = self.node.activity(channel);
        let mut channels = self.channels.borrow_mut();
        channels.set_position(feed, subscriber, number, "");
        Ok(state)
    }

    /// Lets a client that has just subscribed to the statuses have the messages about the users for
    /// whom it asks, and returns their statuses now.
    pub async fn watch(
        &self,
        connection: &Rc<Connection>,
        request: &SubscribeRequest,
        grant: &Grant,
    ) -> Result<Bytes, ClientError> {
        let asked: Watch = match &*request.data {
            [] => Watch::default(),
            data => read(data)?,
        };
        let sees_everybody = self.sees_everybody(connection);
        let ids: BTreeSet<_> = match (&grant.ids, asked.ids) {
            (Some(allowed), None) => allowed.iter().cloned().collect(),
            (Some(allowed), Some(asked)) => {
                let allowed: BTreeSet<_> = allowed.iter().collect();
                let ids = asked.into_iter().filter(|id| allowed.contains(id));
                ids.collect()
            }
            (None, Some(asked)) if sees_everybody => asked.into_iter().collect(),
            (None, None) if sees_everybody => return Err(ClientError::BAD_REQUEST),
            (None, _) => return Err(ClientError::PERMISSION_DENIED),
        };
        if ids.len() > self.node.config.statuses.max_watched.get() {
            return Err(ClientError::LIMIT_EXCEEDED);
        }

        let mut users = Vec::with_capacity(ids.len());
        {
            let mut watched = self.watched.borrow_mut();
            for id in ids {
                let name = watched.name(&id);
                let name = name.unwrap_or_else(|| self.node.watched.join(&id, self.index).0);
                let watcher = watched.add(&name, connection, FEED_READER);
                users.push((name, watcher.place));
            }
        }
        connection.with_subscription(STATUS_CHANNEL, |subscription| {
            subscription.extra = Some(Box::new(Extra::Watched(users)));
        });
        self.learn_statuses(connection).await
    }

    /// Returns the statuses of those whom the client watches now, and says that it needs what comes
    /// after them, whether it watches them for the first time or has missed something.
    pub async fn learn_statuses(&self, connection: &Connection) -> Result<Bytes, ClientError> {
        let users = connection.with_subscription(STATUS_CHANNEL, |subscription| {
            let mut watched = self.watched.borrow_mut();
            for (user, place) in subscription.watched() {
                watched.close(user, connection.subscriber(*place));
            }
            subscription.watched().to_vec()
        });
        let users = users.unwrap_or_default();
        let names: Vec<_> = users.iter().map(|(name, _)| Arc::clone(name)).collect();
        let statuses = self.node.watch(&names).await?;
        let mut watched = self.watched.borrow_mut();
        let statuses = users.iter().zip(&statuses).map(|((user, place), found)| {
            let (status, number) = found;
            watched.set_position(user, connection.subscriber(*place), *number, "");
            (&**user, status)
        });
        Ok(status_json(statuses))
    }

    /// Whether the client may watch any user that it names.
    fn sees_everybody(&self, connection: &Connection) -> bool {
        connection.may(STATUS_CHANNEL, self.node.config.statuses.watch)
    }

    /// Whether the client may go on to watch all those whom it watches, now that a grant names
    /// these, or nobody in particular.
    pub fn may_still_watch(&self, connection: &Connection, allowed: Option<&[String]>) -> bool {
        let Some(allowed) = allowed else {
            return self.sees_everybody(connection);
        };
        let may_watch = connection.with_subscription(STATUS_CHANNEL, |subscription| {
            // Both can be long lists.
            let allowed: BTreeSet<&str> = allowed.iter().map(String::as_str).collect();
            let mut users = subscription.watched().iter();
            users.all(|(user, _)| allowed.contains(&**user))
        });
        may_watch != Some(false)
    }

    /// Lets the client have the messages about those whom it watches. Returns whether it gets
    /// everything that came after the statuses that it knows.
    pub fn open_watched(&self, connection: &Connection, subscription: &Subscription) -> bool {
        let mut watched = self.watched.borrow_mut();
        let mut results = subscription
            .watched()
            .iter()
            .map(|(user, place)| watched.open(user, connection.subscriber(*place)));
        results.all(|is_complete| is_complete)
    }

    /// Lets the client have no more messages about those whom it watches.
    pub fn silence_watched(&self, connection: &Connection, subscription: &Subscription) {
        let mut watched = self.watched.borrow_mut();
        for (user, place) in subscription.watched() {
            watched.silence(user, connection.subscriber(*place));
        }
    }

    /// Ends what [`Self::watch`] started.
    pub fn unwatch(&self, connection: &Connection, subscription: &Subscription) {
        let mut watched = self.watched.borrow_mut();
        for (user, place) in subscription.watched() {
            if watched.remove(user, connection.subscriber(*place)) {
                self.node.unwatch(user, self.index);
            }
        }
    }
}

impl Subscription {
    /// The users whom the client watches with it, each with the place among their watchers.
    fn watched(&self) -> &[(Arc<str>, usize)] {
        match self.extra.as_deref() {
            Some(Extra::Watched(users)) => users,
            _ => &[],
        }
    }
}

impl Connection {
    /// As whom others know the client.
    fn actor(&self) -> Actor {
        match self.user() {
            Some(user) => Actor::User(Arc::clone(&user.name)),
            None => Actor::Connection(self.id),
        }
    }

    /// Whether the client may do this in the channel of the subscription.
    fn may_act(&self, subscription: &Subscription, kind: &ActivityKind) -> bool {
        let by_settings = || kind.set.allows(self.user().is_some(), || true);
        subscription.may_act.unwrap_or_else(by_settings)
    }
}

/// Counts an update. Returns whether it is allowed at this time. One may come early, because timers
/// are not exact, and so that a client can stop something and start again at once.
fn count(extra: &mut Option<Box<Extra>>, kind: &str, now: u64, min_interval: Duration) -> bool {
    let extra = extra.get_or_insert_with(|| Box::new(Extra::Used(Vec::with_capacity(1))));
    let Extra::Used(kinds) = &mut **extra else {
        return false;
    };
    let index = kinds.iter().position(|(used, _)| **used == *kind);
    let index = index.unwrap_or_else(|| {
        kinds.push((kind.into(), 0));
        kinds.len() - 1
    });
    let interval = min_interval.as_nanos() as u64;
    let end = &mut kinds[index].1;
    let is_allowed = *end <= now + interval;
    if is_allowed {
        *end = (*end).max(now) + interval;
    }
    is_allowed
}

fn read<T: DeserializeOwned>(request: &[u8]) -> Result<T, ClientError> {
    serde_json::from_slice(request).map_err(|_| ClientError::BAD_REQUEST)
}

fn json(value: &impl Serialize) -> Bytes {
    let json = to_raw_value(value).expect("numbers can be written as JSON");
    String::from(Box::<str>::from(json)).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_update_may_come_early() {
        let mut extra = None;
        let interval = Duration::from_nanos(100);
        let mut count = |kind, now| super::count(&mut extra, kind, now, interval);
        assert!(count("cursor", 1000) && count("cursor", 1000));
        assert!(!count("cursor", 1000) && !count("cursor", 1099));
        assert!(count("cursor", 1100) && count("typing", 1100));
        for now in (1200..5000).step_by(100) {
            assert!(count("cursor", now) && !count("cursor", now));
        }
        assert!(count("cursor", 9000) && count("cursor", 9000));
    }
}
