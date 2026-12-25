use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use tokio::sync::mpsc;

use super::{ChannelPattern, Node, ShardIndex, ShardMessage, shared, stripes::Stripes};
use crate::codes::ClientError;

/// The channels that have subscribers on this node, and the shards where these are.
#[derive(Default)]
pub struct Channels(Stripes<HashMap<Arc<str>, Vec<ShardIndex>>>);

impl Channels {
    /// Calls `use_shards` with the shards of the channel, if it has any. Calls for one channel do
    /// not overlap, so messages that they send arrive in the same order everywhere.
    pub fn with(&self, channel: &str, use_shards: impl FnOnce(&[ShardIndex])) {
        let stripe = self.0.of(channel);
        if let Some(shards) = stripe.get(channel) {
            use_shards(shards);
        }
    }

    pub fn contains(&self, channel: &str) -> bool {
        self.0.of(channel).contains_key(channel)
    }

    /// Returns the shared name, and whether the channel had no shard before.
    pub fn join(&self, channel: &str, shard: ShardIndex) -> (Arc<str>, bool) {
        let mut stripe = self.0.of(channel);
        let name = shared(stripe.get_key_value(channel), channel);
        let shards = stripe.entry(Arc::clone(&name)).or_default();
        let is_first = shards.is_empty();
        if !shards.contains(&shard) {
            shards.push(shard);
        }
        (name, is_first)
    }

    /// Returns whether no shard is left.
    pub fn leave(&self, channel: &str, shard: ShardIndex) -> bool {
        let mut stripe = self.0.of(channel);
        let Some(shards) = stripe.get_mut(channel) else {
            return true;
        };
        shards.retain(|other| *other != shard);
        let is_empty = shards.is_empty();
        if is_empty {
            stripe.remove(channel);
        }
        is_empty
    }

    pub fn names(&self) -> Vec<Arc<str>> {
        let mut names = Vec::new();
        for index in 0..Stripes::<()>::COUNT {
            names.extend(self.0.at(index).keys().cloned());
        }
        names
    }

    pub fn len(&self) -> u32 {
        self.0.sum(HashMap::len)
    }
}

impl Node {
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

    pub(super) async fn channels_here(&self, pattern: ChannelPattern) -> BTreeMap<String, u32> {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shards(channels: &Channels, channel: &str) -> Vec<ShardIndex> {
        let mut found = Vec::new();
        channels.with(channel, |shards| found.extend_from_slice(shards));
        found
    }

    #[test]
    fn knows_the_shards_with_subscribers() {
        let channels = Channels::default();
        assert!(channels.join("news", 0).1);
        assert!(!channels.join("news", 3).1);
        channels.join("news", 3);
        assert_eq!(shards(&channels, "news"), [0, 3]);
        assert_eq!(channels.names(), [Arc::from("news")]);

        assert!(!channels.leave("news", 0));
        assert_eq!(shards(&channels, "news"), [3]);
        assert!(channels.contains("news"));
        assert!(channels.leave("news", 3));
        assert!(shards(&channels, "news").is_empty());
        assert!(!channels.contains("news"));
    }
}
