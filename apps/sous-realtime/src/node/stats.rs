//! What happens on a shard, in numbers that telemetry reads. Only the shard writes them, so they
//! cost it almost nothing.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
    },
};

use crate::codes;

#[derive(Default)]
pub struct Stats {
    pub subscriptions: Level,
    /// Messages from clients. One can hold several commands.
    pub received_messages: Counter,
    pub received_bytes: Counter,
    /// Replies and pushes to clients.
    pub sent_messages: Counter,
    pub sent_bytes: Counter,
    /// Clients that got everything that they had missed.
    pub recovered: Counter,
    /// Clients that missed more than the history had.
    pub not_recovered: Counter,
    /// Commands by the name of their method.
    pub commands: CountersBy<&'static str>,
    /// Commands that failed, by the code of the error.
    pub errors: CountersBy<Code>,
    /// Connections that the server ended, by the code of the disconnect.
    pub disconnects: CountersBy<Code>,
}

/// Goes only up. Several threads must not write to the same one at the same time.
#[derive(Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn add(&self, amount: u64) {
        self.0.store(self.0.load(Relaxed) + amount, Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

/// Goes up and down.
#[derive(Default)]
pub struct Level(AtomicU32);

impl Level {
    pub fn add(&self, amount: u32) {
        self.0.fetch_add(amount, Relaxed);
    }

    pub fn subtract(&self, amount: u32) {
        self.0.fetch_sub(amount, Relaxed);
    }

    pub fn get(&self) -> u32 {
        self.0.load(Relaxed)
    }
}

/// The code of an error or a disconnect. The backend can choose any, and each would take memory and
/// a series of the metric, so those that are not in [`codes`] count together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Code {
    Own(u32),
    Other,
}

impl From<u32> for Code {
    fn from(code: u32) -> Self {
        if codes::is_own(code) {
            Self::Own(code)
        } else {
            Self::Other
        }
    }
}

impl From<u16> for Code {
    fn from(code: u16) -> Self {
        u32::from(code).into()
    }
}

impl fmt::Display for Code {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Own(code) => code.fmt(formatter),
            Self::Other => formatter.write_str("other"),
        }
    }
}

/// One counter for each of a few values.
pub struct CountersBy<K>(Mutex<BTreeMap<K, u64>>);

impl<K> Default for CountersBy<K> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Copy + Ord> CountersBy<K> {
    pub fn add(&self, key: impl Into<K>) {
        let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *counts.entry(key.into()).or_default() += 1;
    }

    pub fn get(&self) -> BTreeMap<K, u64> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codes::{ClientError, Disconnect};

    #[test]
    fn codes_of_the_backend_count_together() {
        let stats = Stats::default();
        for code in [ClientError::INTERNAL.code, 101, 400, u32::MAX] {
            stats.errors.add(code);
        }
        for code in [Disconnect::INAPPROPRIATE_PROTOCOL.code, 4000, 4999] {
            stats.disconnects.add(code);
        }
        let errors = BTreeMap::from([(Code::Own(100), 1), (Code::Other, 3)]);
        assert_eq!(stats.errors.get(), errors);
        let disconnects = BTreeMap::from([(Code::Own(3506), 1), (Code::Other, 2)]);
        assert_eq!(stats.disconnects.get(), disconnects);
    }
}
