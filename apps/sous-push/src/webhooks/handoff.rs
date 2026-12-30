//! Hands new batches from the recorder to the sender, so that nobody has to read them from the
//! database.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

use tokio::sync::mpsc;

use super::EventBatch;

/// The bytes of batches that this node may hold.
pub(super) const CAPACITY: usize = 8 * 1024 * 1024;

pub fn handoff() -> (EventSender, EventReceiver) {
    let (batches, receiver) = mpsc::unbounded_channel();
    let memory = EventMemory::default();
    let sender = EventSender {
        batches,
        memory: memory.clone(),
    };
    let receiver = EventReceiver {
        batches: receiver,
        memory,
    };
    (sender, receiver)
}

/// Counts the bytes of the batches that this node holds, those from the table too.
#[derive(Clone, Default)]
pub struct EventMemory(Arc<AtomicUsize>);

impl EventMemory {
    pub fn add(&self, bytes: usize) {
        self.0.fetch_add(bytes, Relaxed);
    }

    pub fn remove(&self, bytes: usize) {
        self.0.fetch_sub(bytes, Relaxed);
    }

    pub fn used(&self) -> usize {
        self.0.load(Relaxed)
    }
}

#[derive(Clone)]
pub struct EventSender {
    batches: mpsc::UnboundedSender<EventBatch>,
    memory: EventMemory,
}

impl EventSender {
    /// Whether this node should hold the lease of new batches. Without room, they are stored without
    /// one, and taken from the table later.
    pub fn has_room(&self) -> bool {
        self.used() < CAPACITY && !self.batches.is_closed()
    }

    pub fn used(&self) -> usize {
        self.memory.used()
    }

    /// Hands over batches that were stored with the lease of this node. It never waits. When the
    /// sender has stopped, the batches wait in the table until the node gives up its lease.
    pub fn send(&self, batches: Vec<EventBatch>) {
        for batch in batches {
            let size = batch.body.len();
            self.memory.add(size);
            if self.batches.send(batch).is_err() {
                self.memory.remove(size);
            }
        }
    }
}

pub struct EventReceiver {
    batches: mpsc::UnboundedReceiver<EventBatch>,
    pub(super) memory: EventMemory,
}

impl EventReceiver {
    /// The next batch, or `None` when no sender is left. Whoever still holds it adds it to the memory
    /// again.
    pub async fn receive(&mut self) -> Option<EventBatch> {
        let batch = self.batches.recv().await?;
        self.memory.remove(batch.body.len());
        Some(batch)
    }

    /// Takes no more batches. Those that were handed over before can still be received.
    pub fn close(&mut self) {
        self.batches.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventBatchId, Lane};

    fn batch(size: usize) -> EventBatch {
        EventBatch {
            id: EventBatchId::new(),
            webhook: "main".into(),
            lane: Lane::Direct,
            tries: 1,
            count: 1,
            body: vec![b'a'; size].into(),
        }
    }

    #[tokio::test]
    async fn has_room_again_when_the_sender_took_a_batch() {
        let (sender, mut receiver) = handoff();
        assert!(sender.has_room());
        sender.send(vec![batch(1), batch(CAPACITY)]);
        assert!(!sender.has_room());
        assert_eq!(receiver.receive().await.unwrap().body.len(), 1);
        assert!(!sender.has_room());
        receiver.receive().await.unwrap();
        assert!(sender.has_room());
        assert_eq!(sender.used(), 0);
    }

    #[tokio::test]
    async fn a_closed_receiver_still_has_what_was_handed_over() {
        let (sender, mut receiver) = handoff();
        sender.send(vec![batch(1)]);
        receiver.close();
        assert!(!sender.has_room());
        sender.send(vec![batch(2)]);
        assert_eq!(sender.used(), 1);
        assert_eq!(receiver.receive().await.unwrap().body.len(), 1);
        assert_eq!(receiver.receive().await, None);
    }

    #[tokio::test]
    async fn counts_nothing_that_nobody_receives() {
        let (sender, receiver) = handoff();
        drop(receiver);
        sender.send(vec![batch(10)]);
        assert_eq!(sender.used(), 0);
        assert!(!sender.has_room());
    }
}
