//! Messages that Redis has sent and nobody has handled yet.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use futures_util::StreamExt;
use redis::{Msg, aio::PubSubStream};
use tokio::sync::mpsc;
use tracing::warn;

use super::Down;

/// Bytes that may wait in the [`Queue`]. The client library would take any number, and Redis itself ends the
/// connection of a node that is too slow only when it has noticed that.
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;

/// About how much memory a message takes besides its contents.
const OVERHEAD: usize = 100;

pub struct Queue {
    waiting_bytes: AtomicUsize,
    sender: mpsc::UnboundedSender<Msg>,
}

impl Queue {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Msg>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let queue = Self {
            waiting_bytes: AtomicUsize::new(0),
            sender,
        };
        (queue, receiver)
    }

    /// Collects messages until the connection ends, or until too many wait. Then the session has to
    /// end, and the next one finds out what is missing.
    pub async fn fill(&self, mut stream: PubSubStream) -> Result<(), Down> {
        while let Some(message) = stream.next().await {
            if !self.add(message) {
                warn!("messages arrive from Redis faster than the node can pass them on");
                break;
            }
        }
        Err(Down)
    }

    /// Returns `false` when too many wait already.
    fn add(&self, message: Msg) -> bool {
        let size = size(&message);
        let is_added = self.waiting_bytes.fetch_add(size, Relaxed) + size <= MAX_QUEUED_BYTES;
        if is_added {
            let _ = self.sender.send(message);
        }
        is_added
    }

    /// Says that a message no longer waits.
    pub fn took(&self, message: &Msg) {
        self.waiting_bytes.fetch_sub(size(message), Relaxed);
    }
}

fn size(message: &Msg) -> usize {
    message.get_channel_name().len() + message.get_payload_bytes().len() + OVERHEAD
}

#[cfg(test)]
mod tests {
    use redis::Value;

    use super::*;

    #[test]
    fn only_some_messages_can_wait() {
        const SIZE: usize = 1024 * 1024;
        let message = || {
            let parts = [&b"message"[..], b"news", &[0; SIZE]];
            let parts = parts.map(|part| Value::BulkString(part.to_vec()));
            Msg::from_owned_value(Value::Array(parts.into())).unwrap()
        };
        let (queue, mut messages) = Queue::new();
        let added = (0..).take_while(|_| queue.add(message())).count();
        assert_eq!(added, MAX_QUEUED_BYTES / SIZE - 1);

        let (queue, _) = Queue::new();
        for _ in 0..2 * added {
            assert!(queue.add(message()));
            queue.took(&message());
        }
        assert_eq!(
            std::iter::from_fn(|| messages.try_recv().ok()).count(),
            added
        );
    }
}
