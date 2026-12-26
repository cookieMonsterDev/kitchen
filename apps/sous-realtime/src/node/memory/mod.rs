//! Keeps the history and the presence of channels in the memory of this node.

mod keys;
mod presence;
mod stream;
mod streams;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, num::NonZeroUsize, time::Instant};

use tokio::task::yield_now;

use super::{PublishOptions, Recovery, stripes::Stripes};
use crate::{
    codes::ClientError,
    config::Namespace,
    protocol::{
        ClientInfo, HistoryRequest, HistoryResult, PresenceResult, PresenceStatsResult,
        Publication, StreamPosition,
    },
};
use presence::Members;
use streams::Streams;

/// Milliseconds since the memory was created. Every publication has such a time, and an `Instant`
/// would be twice as large.
type Millis = u64;

/// Its locks are taken before those of `Channels`, for example by `send`, and never after them.
pub struct Memory {
    created_at: Instant,
    /// Channels in each stripe of which only the position is remembered.
    max_idle: usize,
    streams: Stripes<Streams>,
    presence: Stripes<HashMap<Box<str>, Members>>,
}

impl Memory {
    /// Remembers the positions of about `max_idle_channels` when nothing else is left of them.
    pub fn new(max_idle_channels: NonZeroUsize) -> Self {
        Self {
            created_at: Instant::now(),
            max_idle: max_idle_channels.get().div_ceil(Stripes::<Streams>::COUNT),
            streams: Stripes::default(),
            presence: Stripes::default(),
        }
    }

    /// Adds the publication to the history if there is one, and passes it on with `send`, unless
    /// its key or version tells that it was published before. Publications of one channel are sent
    /// in the order of their offsets.
    pub fn publish(
        &self,
        channel: &str,
        history: Option<&Namespace>,
        mut publication: Publication,
        options: &PublishOptions,
        send: impl FnOnce(Publication, StreamPosition),
    ) -> StreamPosition {
        let mut streams = self.streams.of(channel);
        // Read under the lock, so that the times in a stream never go back.
        let now = self.now();
        streams.change(channel, |stream| {
            let key = options.idempotency_key.as_deref();
            if let Some(position) = key.and_then(|key| stream.position_of(key, now)) {
                return position;
            }
            let mut position = StreamPosition::default();
            if let Some(namespace) = history {
                if stream.has_version(options) {
                    return stream.position();
                }
                stream.set_version(options);
                stream.append(&mut publication, namespace, now);
                position = stream.position();
            }
            if let Some(key) = key {
                stream.add_key(key, position.offset, now);
            }
            send(publication, position.clone());
            position
        })
    }

    /// Fails with `UNRECOVERABLE_POSITION` when `since` is of another epoch. When only some of the
    /// publications after it are gone, their offsets show that. The result has only as many as fit
    /// into `max_bytes`, but at least one.
    pub fn history(
        &self,
        namespace: &Namespace,
        request: &HistoryRequest,
        max_bytes: usize,
    ) -> Result<HistoryResult, ClientError> {
        let mut streams = self.streams.of(&request.channel);
        let now = self.now();
        streams.change(&request.channel, |stream| {
            stream.keep_position(namespace, now);
            stream.history(request, max_bytes, now)
        })
    }

    /// The position, the versions and the keys stay, so that subscribers do not notice it.
    pub fn remove_history(&self, channel: &str) {
        let mut streams = self.streams.of(channel);
        let removed = streams.change_existing(channel, |stream| stream.take_publications());
        // To free thousands of them takes a while.
        drop(streams);
        drop(removed);
    }

    pub fn recover(
        &self,
        channel: &str,
        namespace: &Namespace,
        since: Option<&StreamPosition>,
        max_bytes: usize,
    ) -> Recovery {
        let mut streams = self.streams.of(channel);
        let now = self.now();
        streams.change(channel, |stream| {
            stream.keep_position(namespace, now);
            stream.recover(since, namespace, max_bytes, now)
        })
    }

    /// Remembers the position of the channel, if it has one, as long as after any other use.
    /// Called when subscribers leave, because they may come back.
    pub fn keep_position(&self, channel: &str, namespace: &Namespace) {
        let mut streams = self.streams.of(channel);
        let now = self.now();
        streams.change_existing(channel, |stream| stream.keep_position(namespace, now));
    }

    /// Called when the last subscriber has left, because there is a limit for channels without.
    pub fn rest(&self, channel: &str) {
        self.streams.of(channel).rest(channel);
    }

    /// Removes what has expired. In between it lets go of the lock and of the thread. The position
    /// of a channel for which `has_subscribers` is true stays.
    pub async fn clean_up(&self, has_subscribers: impl Fn(&str) -> bool) {
        for index in 0..Stripes::<Streams>::COUNT {
            while self
                .streams
                .at(index)
                .clean_up(self.now(), self.max_idle, &has_subscribers)
            {
                yield_now().await;
            }
            yield_now().await;
        }
    }

    pub fn enter(&self, channel: &str, client: &ClientInfo, announces: bool) {
        let mut presence = self.presence.of(channel);
        if let Some(members) = presence.get_mut(channel) {
            return members.enter(client, announces);
        }
        let members = presence.entry(channel.into()).or_default();
        members.enter(client, announces);
    }

    /// Calls `use_it` with every client that is present, its channel, and whether it announces
    /// itself. No client enters or exits the same channel meanwhile.
    pub fn for_each_present(&self, mut use_it: impl FnMut(&str, ClientInfo, bool)) {
        for index in 0..Stripes::<()>::COUNT {
            for (channel, members) in &*self.presence.at(index) {
                for (client, announces) in members.iter() {
                    use_it(channel, client, announces);
                }
            }
        }
    }

    pub fn exit(&self, channel: &str, client: &str) {
        let mut presence = self.presence.of(channel);
        if let Some(members) = presence.get_mut(channel) {
            members.exit(client);
            if members.is_empty() {
                presence.remove(channel);
            }
        }
    }

    pub fn presence(&self, channel: &str) -> PresenceResult {
        let presence = self.presence.of(channel);
        let members = presence.get(channel);
        members.map(Members::all).unwrap_or_default()
    }

    pub fn presence_stats(&self, channel: &str) -> PresenceStatsResult {
        let presence = self.presence.of(channel);
        let members = presence.get(channel);
        members.map(Members::stats).unwrap_or_default()
    }

    /// Lets the time of the memory pass.
    #[cfg(test)]
    pub fn advance(&mut self, time: std::time::Duration) {
        self.created_at -= time;
    }

    fn now(&self) -> Millis {
        self.created_at.elapsed().as_millis() as Millis
    }
}
