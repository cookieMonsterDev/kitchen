use std::sync::{
    Arc,
    atomic::{
        AtomicU32, AtomicUsize,
        Ordering::{Relaxed, SeqCst},
    },
};

use tokio::sync::mpsc;

use super::Broadcast;
use crate::protocol::Encoding;

/// A message for a shard.
pub enum ShardMessage {
    Broadcast(Arc<Broadcast>),
    /// A connection that arrived at another shard, after its handshake.
    Connection(std::net::TcpStream, Encoding),
}

impl ShardMessage {
    /// About how much memory it takes while it waits.
    fn size(&self) -> usize {
        match self {
            Self::Broadcast(broadcast) => broadcast.size(),
            Self::Connection(..) => size_of::<Self>(),
        }
    }
}

/// What a shard tells the others about itself.
#[derive(Default)]
struct Load {
    waiting_bytes: AtomicUsize,
    connections: AtomicU32,
}

/// The way to a shard.
pub struct Outbox {
    sender: mpsc::UnboundedSender<ShardMessage>,
    load: Arc<Load>,
}

/// What arrives at a shard.
pub struct Inbox {
    receiver: mpsc::UnboundedReceiver<ShardMessage>,
    load: Arc<Load>,
}

pub fn channel() -> (Outbox, Inbox) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let load = Arc::new(Load::default());
    let outbox = Outbox {
        sender,
        load: Arc::clone(&load),
    };
    (outbox, Inbox { receiver, load })
}

impl Outbox {
    /// Returns how many bytes now wait. When the shard has stopped, together with its connections,
    /// the message is dropped.
    pub fn send(&self, message: ShardMessage) -> usize {
        let size = message.size();
        let waiting = self.load.waiting_bytes.fetch_add(size, SeqCst) + size;
        if self.sender.send(message).is_err() {
            self.load.waiting_bytes.store(0, SeqCst);
            return 0;
        }
        waiting
    }

    pub fn waiting_bytes(&self) -> usize {
        self.load.waiting_bytes.load(SeqCst)
    }

    pub fn connections(&self) -> u32 {
        self.load.connections.load(Relaxed)
    }

    pub fn add_connection(&self) {
        self.load.connections.fetch_add(1, Relaxed);
    }

    pub fn remove_connection(&self) {
        self.load.connections.fetch_sub(1, Relaxed);
    }
}

impl Inbox {
    /// Waits for messages, and appends up to `limit` of them. When it is cancelled, no message is
    /// lost.
    pub async fn receive(&mut self, messages: &mut Vec<ShardMessage>, limit: usize) {
        let start = messages.len();
        self.receiver.recv_many(messages, limit).await;
        self.received(&messages[start..]);
    }

    /// Like [`Self::receive`], for the messages that are already there.
    pub fn try_receive(&mut self, messages: &mut Vec<ShardMessage>, limit: usize) {
        let start = messages.len();
        while messages.len() - start < limit
            && let Ok(message) = self.receiver.try_recv()
        {
            messages.push(message);
        }
        self.received(&messages[start..]);
    }

    pub fn is_empty(&self) -> bool {
        self.receiver.is_empty()
    }

    fn received(&self, messages: &[ShardMessage]) {
        let size = messages.iter().map(ShardMessage::size).sum();
        self.load.waiting_bytes.fetch_sub(size, SeqCst);
    }
}
