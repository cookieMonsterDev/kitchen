use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::ShardIndex;

/// Channels with the same stripe wait for each other, others do not.
const STRIPES: usize = 256;

type Stripe = HashMap<Arc<str>, Vec<ShardIndex>, RandomState>;

/// The channels that have subscribers on this node, and the shards where these are.
pub struct Channels {
    hasher: RandomState,
    stripes: Box<[Mutex<Stripe>]>,
}

impl Default for Channels {
    fn default() -> Self {
        Self {
            hasher: RandomState::new(),
            stripes: (0..STRIPES).map(|_| Mutex::default()).collect(),
        }
    }
}

impl Channels {
    /// Calls `use_shards` with the shards of the channel, if it has any. Calls for one channel do
    /// not overlap, so messages that they send arrive in the same order everywhere.
    pub fn with(&self, channel: &str, use_shards: impl FnOnce(&[ShardIndex])) {
        let stripe = self.stripe(channel);
        if let Some(shards) = stripe.get(channel) {
            use_shards(shards);
        }
    }

    pub fn join(&self, channel: &str, shard: ShardIndex) -> Arc<str> {
        let mut stripe = self.stripe(channel);
        let name = match stripe.get_key_value(channel) {
            Some((name, _)) => Arc::clone(name),
            None => Arc::from(channel),
        };
        let shards = stripe.entry(Arc::clone(&name)).or_default();
        if !shards.contains(&shard) {
            shards.push(shard);
        }
        name
    }

    pub fn leave(&self, channel: &str, shard: ShardIndex) {
        let mut stripe = self.stripe(channel);
        let Some(shards) = stripe.get_mut(channel) else {
            return;
        };
        shards.retain(|other| *other != shard);
        if shards.is_empty() {
            stripe.remove(channel);
        }
    }

    fn stripe(&self, channel: &str) -> MutexGuard<'_, Stripe> {
        let index = self.hasher.hash_one(channel) as usize % STRIPES;
        self.stripes[index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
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
        channels.join("news", 0);
        channels.join("news", 3);
        channels.join("news", 3);
        assert_eq!(shards(&channels, "news"), [0, 3]);

        channels.leave("news", 0);
        assert_eq!(shards(&channels, "news"), [3]);
        channels.leave("news", 3);
        assert!(shards(&channels, "news").is_empty());
    }
}
