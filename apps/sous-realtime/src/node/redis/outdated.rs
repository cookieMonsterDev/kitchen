use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Mutex, MutexGuard, PoisonError},
};

use tokio::sync::{Notify, oneshot};

use super::Down;

/// What has changed on this node and Redis does not know yet.
///
/// Only the last value of a key counts, however often it changed. One task writes, so nothing
/// overtakes, and what changes while it writes is collected for the next time.
pub struct Outdated<K, V> {
    table: Mutex<Table<K, V>>,
    added: Notify,
}

struct Table<K, V> {
    entries: HashMap<K, V>,
    /// Those who wait until Redis knows everything that was added before.
    waiting: Vec<oneshot::Sender<()>>,
    is_open: bool,
}

/// What was taken to be written.
pub struct Batch<K, V> {
    pub entries: Vec<(K, V)>,
    waiting: Vec<oneshot::Sender<()>>,
}

impl<K, V> Default for Outdated<K, V> {
    fn default() -> Self {
        let table = Table {
            entries: HashMap::new(),
            waiting: Vec::new(),
            is_open: false,
        };
        Self {
            table: Mutex::new(table),
            added: Notify::new(),
        }
    }
}

impl<K: Eq + Hash, V> Outdated<K, V> {
    /// Without a connection to Redis it does nothing, because everything is written after the next
    /// [`Self::open`].
    pub fn add(&self, key: K, value: V) {
        let mut table = self.table();
        if table.is_open {
            table.entries.insert(key, value);
            self.added.notify_one();
        }
    }

    /// Waits until Redis knows everything that was added before.
    pub async fn written(&self) -> Result<(), Down> {
        let (sender, written) = oneshot::channel();
        {
            let mut table = self.table();
            if !table.is_open {
                return Err(Down);
            }
            table.waiting.push(sender);
            self.added.notify_one();
        }
        written.await.map_err(|_| Down)
    }

    /// Waits until there is something to write, and takes all of it.
    pub async fn take(&self) -> Batch<K, V> {
        loop {
            let added = self.added.notified();
            {
                let mut table = self.table();
                if !table.entries.is_empty() || !table.waiting.is_empty() {
                    return Batch {
                        entries: std::mem::take(&mut table.entries).into_iter().collect(),
                        waiting: std::mem::take(&mut table.waiting),
                    };
                }
            }
            added.await;
        }
    }

    /// Begins to collect. The caller adds everything that is true now after that.
    pub fn open(&self) {
        self.table().is_open = true;
    }

    pub fn is_open(&self) -> bool {
        self.table().is_open
    }

    /// Forgets what was collected. Those who wait get an error.
    pub fn close(&self) {
        let mut table = self.table();
        table.is_open = false;
        table.entries = HashMap::new();
        table.waiting = Vec::new();
    }

    fn table(&self) -> MutexGuard<'_, Table<K, V>> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<K, V> Batch<K, V> {
    /// Tells those who wait that Redis knows it. Without that they get an error.
    pub fn finish(self) {
        for sender in self.waiting {
            let _ = sender.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{FutureExt, poll};

    use super::*;

    #[tokio::test]
    async fn collects_the_last_values_and_tells_those_who_wait() {
        let outdated = Outdated::default();
        assert!(outdated.written().await.is_err());
        outdated.add("a", 1);
        assert!(outdated.take().now_or_never().is_none());

        outdated.open();
        outdated.add("a", 2);
        outdated.add("a", 3);
        let mut first = Box::pin(outdated.written());
        assert!(poll!(&mut first).is_pending());
        let batch = outdated.take().await;
        assert_eq!(batch.entries, [("a", 3)]);
        // This is a new change.
        outdated.add("a", 4);
        let mut second = Box::pin(outdated.written());
        assert!(poll!(&mut second).is_pending());
        batch.finish();
        assert!(first.await.is_ok());
        assert!(poll!(&mut second).is_pending());
        drop(outdated.take().await);
        assert!(second.await.is_err());

        let mut failed = Box::pin(outdated.written());
        assert!(poll!(&mut failed).is_pending());
        outdated.add("b", 1);
        outdated.close();
        assert!(failed.await.is_err());
        assert!(outdated.take().now_or_never().is_none());
    }
}
