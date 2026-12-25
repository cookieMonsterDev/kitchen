use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use super::Millis;

/// How long a message with the same key is not published again.
const LIFETIME: Millis = 5 * 60 * 1000;

/// The idempotency keys of the messages to one channel.
#[derive(Default)]
pub struct Keys {
    published: BTreeMap<Arc<str>, Published>,
    /// When which key expires, from the oldest to the newest.
    expiries: VecDeque<(Millis, Arc<str>)>,
}

struct Published {
    offset: u64,
    expires_at: Millis,
}

impl Keys {
    /// Returns the offset of the message that was published with the key, if there is one.
    pub fn offset(&self, key: &str, now: Millis) -> Option<u64> {
        let published = self.published.get(key)?;
        (published.expires_at > now).then_some(published.offset)
    }

    pub fn insert(&mut self, key: &str, offset: u64, now: Millis) {
        let key = Arc::<str>::from(key);
        let expires_at = now + LIFETIME;
        self.expiries.push_back((expires_at, Arc::clone(&key)));
        self.published.insert(key, Published { offset, expires_at });
    }

    pub fn is_empty(&self) -> bool {
        self.expiries.is_empty()
    }

    pub fn next_expiry(&self) -> Option<Millis> {
        self.expiries.front().map(|(expires_at, _)| *expires_at)
    }

    /// Removes up to `limit` keys that have expired. Returns how many there were.
    pub fn remove_expired(&mut self, now: Millis, limit: usize) -> usize {
        let oldest = self.expiries.iter().take(limit);
        let expired = oldest.take_while(|(expires_at, _)| *expires_at <= now);
        let count = expired.count();
        for (_, key) in self.expiries.drain(..count) {
            // It may have been used again since it expired.
            let published = self.published.get(&key);
            if published.is_some_and(|published| published.expires_at <= now) {
                self.published.remove(&key);
            }
        }
        count
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.published.len()
    }
}
