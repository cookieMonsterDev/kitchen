use std::{collections::HashMap, sync::Arc};

use super::{ShardIndex, stripes::Stripes};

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
        let name = match stripe.get_key_value(channel) {
            Some((name, _)) => Arc::clone(name),
            None => Arc::from(channel),
        };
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
