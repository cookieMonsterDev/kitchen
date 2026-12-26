//! What the server itself tells: what clients do in the channels, and which status users have.

use std::{future::ready, sync::Arc};

use bytes::Bytes;
use futures_util::future::try_join_all;

use super::{
    Broadcast, Node, ShardIndex,
    activity::{Activities, Changes},
    status::{self, Status},
};
use crate::{
    codes::ClientError,
    config::{ACTIVITY, split},
    protocol::{Publication, Push, StreamPosition},
};

/// A channel whose messages come from the server itself. Nobody publishes there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feed<'a> {
    /// What clients do in this channel.
    Activity(&'a str),
    /// The statuses of the users for whom each subscriber asks.
    Status,
}

/// The channel with the statuses.
pub const STATUS_CHANNEL: &str = "status";

/// The channel with the activities in another channel.
pub fn activity_channel(channel: &str) -> String {
    format!("{ACTIVITY}:{channel}")
}

impl<'a> Feed<'a> {
    /// What the name of the channel says, whether or not there is such a feed.
    pub fn of(channel: &'a str) -> Option<Self> {
        if channel == STATUS_CHANNEL {
            return Some(Self::Status);
        }
        let (namespace, name) = split(channel);
        (namespace == ACTIVITY).then_some(Self::Activity(name))
    }
}

impl Node {
    /// The feed with this name. While the app uses no activity or no statuses, their names are like
    /// any other.
    pub fn feed<'a>(&self, channel: &'a str) -> Option<Feed<'a>> {
        Feed::of(channel).filter(|feed| match feed {
            Feed::Activity(_) => self.config.namespaces.have_activity(),
            Feed::Status => self.statuses.is_enabled(),
        })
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

    /// Sends what has changed in a channel to its followers on this node.
    pub(super) fn tell_activity(&self, channel: &str, number: u64, changes: &Changes) {
        let feed = activity_channel(channel);
        self.channels.with(&feed, |shards| {
            let (push, position) = feed_message(changes.to_json(), number);
            self.send(shards, Broadcast::new(&feed, push, position));
        });
    }

    /// Sends a status to the watchers on this node.
    pub(super) fn tell_status(&self, user: &str, number: u64, status: &Status) {
        self.watched.with(user, |shards| {
            let (push, position) = feed_message(status::to_json([(user, status)]), number);
            self.send(shards, Broadcast::about(user, push, position));
        });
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
    use std::time::Duration;

    use uuid::Uuid;

    use super::{
        super::{delivery::CONGESTION_BYTES, testing::node},
        *,
    };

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
            assert!(node.waiting_bytes() < 2 * CONGESTION_BYTES);
            inboxes[0].try_receive(&mut messages, usize::MAX);
            assert!(!messages.is_empty());
            told += messages.drain(..).len();
            node.relieve();
        }
    }
}
