//! The batches in the database, for all webhooks.

use std::{sync::Arc, time::Duration};

use tokio::{sync::mpsc::UnboundedReceiver, time::timeout};
use tokio_util::sync::CancellationToken;

use super::{EventBatch, EventQueue, EventsEnded};
use crate::outage::OutageLog;

/// How long to wait after a failure of the database.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// The most that one statement ends.
const MAX_ENDED: usize = 1000;

#[derive(Clone)]
pub struct Table {
    queue: Arc<dyn EventQueue>,
    outage_log: Arc<OutageLog>,
}

impl Table {
    pub fn new(queue: Arc<dyn EventQueue>, outage_log: Arc<OutageLog>) -> Self {
        Self { queue, outage_log }
    }

    /// Takes batches that are due. None while the database fails.
    pub async fn take(&self, webhook: &str, limit: usize) -> Vec<EventBatch> {
        match self.queue.take_events(webhook, limit as u32).await {
            Ok(batches) => {
                self.outage_log.record_success();
                batches
            }
            Err(error) => {
                self.outage_log.record_failure(&error);
                Vec::new()
            }
        }
    }

    /// Stores what became of batches, until no sender is left. What ends during one statement goes
    /// into the next one together.
    ///
    /// During an outage, it tries again until `abort`. The batches then stay with the lease of this
    /// node, and are sent again after it.
    pub async fn record(self, mut ended: UnboundedReceiver<EventsEnded>, abort: CancellationToken) {
        let mut batches = Vec::new();
        while ended.recv_many(&mut batches, MAX_ENDED).await > 0 {
            loop {
                match self.queue.end_events(batches.clone()).await {
                    Ok(()) => {
                        self.outage_log.record_success();
                        break;
                    }
                    Err(error) => self.outage_log.record_failure(&error),
                }
                if abort.is_cancelled() {
                    break;
                }
                let _ = timeout(RETRY_INTERVAL, abort.cancelled()).await;
            }
            batches.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use kitchen_telemetry::testing::Logs;
    use tokio::{sync::mpsc::unbounded_channel, time::Instant};

    use super::*;
    use crate::{
        model::Lane,
        webhooks::{
            EventsEnd,
            testing::{MemoryQueue, RowState, event_batch},
        },
    };

    const DELIVERED: RowState = RowState::Ended(EventsEnd::Delivered);

    /// A queue with batches of this node, and what became of them.
    fn delivered(count: usize) -> (Arc<MemoryQueue>, UnboundedReceiver<EventsEnded>) {
        let queue = Arc::new(MemoryQueue::default());
        let (ended, all_ended) = unbounded_channel();
        for _ in 0..count {
            let batch = event_batch(Lane::Direct);
            queue.add_held(&batch);
            let end = EventsEnd::Delivered;
            ended.send(EventsEnded { id: batch.id, end }).unwrap();
        }
        (queue, all_ended)
    }

    fn table_of(queue: &Arc<MemoryQueue>) -> Table {
        let outage_log = OutageLog::new("the database");
        Table::new(Arc::clone(queue) as _, Arc::new(outage_log))
    }

    #[tokio::test]
    async fn stores_many_ends_with_one_statement() {
        let (queue, ended) = delivered(MAX_ENDED + 5);
        let table = table_of(&queue);
        table.record(ended, CancellationToken::new()).await;
        assert_eq!(*queue.ends.lock().unwrap(), [MAX_ENDED, 5]);
    }

    #[tokio::test(start_paused = true)]
    async fn loses_no_end_while_the_database_fails() {
        let (logs, _guards) = Logs::collect();
        let (queue, mut ended) = delivered(1);
        let batch = event_batch(Lane::Direct);
        queue.add_held(&batch);
        let (sender, all_ended) = unbounded_channel();
        sender.send(ended.recv().await.unwrap()).unwrap();
        queue.is_failing.store(true, Relaxed);
        let table = table_of(&queue);
        let recording = table.record(all_ended, CancellationToken::new());
        let outage = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let end = EventsEnd::Delivered;
            sender.send(EventsEnded { id: batch.id, end }).unwrap();
            drop(sender);
            queue.is_failing.store(false, Relaxed);
        };
        tokio::join!(recording, outage);
        assert_eq!(queue.state(batch.id), DELIVERED);
        assert_eq!(*queue.ends.lock().unwrap(), [1, 1]);
        assert_eq!(logs.lines().len(), 1);
    }

    /// All places for requests are taken, so nobody looks for more batches.
    #[tokio::test(start_paused = true)]
    async fn an_outage_ends_with_the_ends_that_are_stored_again() {
        let (logs, _guards) = Logs::collect();
        let (queue, mut ended) = delivered(60);
        queue.is_failing.store(true, Relaxed);
        let table = table_of(&queue);
        let (sender, all_ended) = unbounded_channel();
        let recording = table.record(all_ended, CancellationToken::new());
        let sending = async {
            while let Some(end) = ended.recv().await {
                sender.send(end).unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
                queue.is_failing.store(false, Relaxed);
            }
            drop(sender);
        };
        tokio::join!(recording, sending);
        let lines = logs.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("the outage is over"), "{}", lines[1]);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_at_the_end_when_the_database_fails() {
        let (queue, ended) = delivered(1);
        queue.is_failing.store(true, Relaxed);
        let table = table_of(&queue);
        let abort = CancellationToken::new();
        let started_at = Instant::now();
        let recording = table.clone().record(ended, abort.clone());
        let stopping = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            abort.cancel();
        };
        tokio::join!(recording, stopping);
        assert_eq!(started_at.elapsed(), Duration::from_millis(1500));
        assert!(queue.ends.lock().unwrap().is_empty());
        assert!(table.take("main", 10).await.is_empty());
    }
}
