//! Gives messages to the shards with subscribers, and notices when they cannot keep up.

use std::sync::{Arc, atomic::Ordering::SeqCst};

use super::{Broadcast, Loss, Node, ShardIndex, ShardMessage, inbox::Outbox};
use crate::protocol::{Push, StreamPosition};

/// Bytes that may wait for a shard before the node counts as congested.
pub const CONGESTION_BYTES: usize = 4 * 1024 * 1024;

impl Node {
    /// Sends a push to every subscriber of the channel. `position` is zero without a history.
    pub(super) fn broadcast(&self, channel: &str, push: impl Into<Push>, position: StreamPosition) {
        self.channels.with(channel, |shards| {
            self.send(shards, Broadcast::new(channel, push.into(), position));
        });
    }

    /// Tells the subscribers of the channel who must not miss it that something is lost.
    pub(super) fn lose(&self, channel: &str, loss: Loss) {
        self.channels.with(channel, |shards| {
            let channel: Arc<str> = channel.into();
            for shard in shards {
                let lost = ShardMessage::Lost(Arc::clone(&channel), loss);
                self.shards[usize::from(*shard)].send(lost);
            }
        });
    }

    pub(super) fn send(&self, shards: &[ShardIndex], broadcast: Broadcast) {
        let broadcast = Arc::new(broadcast);
        for shard in shards {
            let message = ShardMessage::Broadcast(Arc::clone(&broadcast));
            let waiting = self.shards[usize::from(*shard)].send(message);
            if waiting > CONGESTION_BYTES {
                self.is_congested.store(true, SeqCst);
                // The shard may have caught up before it could see the change.
                self.relieve();
            }
        }
    }

    /// About how much memory the messages take that no shard has passed on yet.
    pub fn waiting_bytes(&self) -> usize {
        self.shards.iter().map(Outbox::waiting_bytes).sum()
    }

    /// Whether messages arrive faster than a shard can pass them on. Whoever brings further ones
    /// must then wait for [`Self::relieved`], so that the memory for them stays limited.
    pub fn is_congested(&self) -> bool {
        self.is_congested.load(SeqCst)
    }

    /// Waits until the node is no longer congested.
    pub async fn relieved(&self) {
        self.relief.notified().await;
    }

    /// Waits if the node is congested, but only once. Clients that send without a pause can make
    /// it congested again at once, and would otherwise keep out everybody else.
    pub async fn admit(&self) {
        let relieved = self.relief.notified();
        if self.is_congested() {
            relieved.await;
        }
    }

    /// Ends a congestion once every shard has caught up. A shard calls it after it took messages.
    pub fn relieve(&self) {
        let has_caught_up = |shard: &Outbox| shard.waiting_bytes() <= CONGESTION_BYTES / 2;
        if self.is_congested() && self.shards.iter().all(has_caught_up) {
            self.is_congested.store(false, SeqCst);
            self.relief.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        borrow::Cow,
        pin::pin,
        task::{Context, Waker},
    };

    use bytes::Bytes;

    use super::{
        super::{
            PublishOptions,
            testing::{message, node},
        },
        *,
    };

    #[tokio::test]
    async fn is_congested_until_the_shard_has_caught_up() {
        let (node, mut inboxes) = node("[default]", 2);
        node.join("news", 1);
        let data = Bytes::from(vec![b'1'; CONGESTION_BYTES / 8]);
        let publish = async || {
            let message = message(data.clone());
            let namespace = node.namespace("news").unwrap();
            let options = PublishOptions::default();
            let result = node.publish("news", namespace, Cow::Owned(message), &options);
            result.await.unwrap();
        };
        for _ in 0..7 {
            publish().await;
            assert!(!node.is_congested());
        }
        publish().await;
        assert!(node.is_congested());
        let mut waiting = pin!(node.admit());
        let mut context = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut context).is_pending());

        let mut messages = Vec::new();
        inboxes[1].try_receive(&mut messages, 3);
        node.relieve();
        assert!(node.is_congested());
        inboxes[1].try_receive(&mut messages, 2);
        node.relieve();
        assert!(!node.is_congested());

        // Who has waited once goes ahead, even if others were faster.
        for _ in 0..8 {
            publish().await;
        }
        assert!(node.is_congested());
        assert!(waiting.as_mut().poll(&mut context).is_ready());

        // Nothing waits for a shard that has stopped.
        inboxes.truncate(1);
        publish().await;
        node.relieve();
        assert!(!node.is_congested());
    }
}
