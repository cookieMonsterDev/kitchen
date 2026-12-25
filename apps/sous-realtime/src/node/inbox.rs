use std::sync::{
    Arc,
    atomic::{
        AtomicU32, AtomicUsize,
        Ordering::{Relaxed, SeqCst},
    },
};

use bytes::Bytes;
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
};

use super::{Broadcast, Control, Stats};
use crate::{backend::ClientHeaders, frame::Wire, shard::SessionId};

/// Chooses channels by their names.
pub type ChannelFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A client that has done the handshake of WebSocket.
pub struct Arrival<S = TcpStream> {
    pub stream: S,
    pub wire: Wire,
    /// What the backend will need of the request.
    pub headers: ClientHeaders,
}

/// A message for a shard.
pub enum ShardMessage {
    Broadcast(Arc<Broadcast>),
    /// A client that arrived at another shard.
    Arrival(Box<Arrival<std::net::TcpStream>>),
    /// A message of a client that sends with requests of their own. The answer is whether the
    /// client has a connection.
    Request(SessionId, Bytes, oneshot::Sender<bool>),
    Control(Arc<Control>),
    /// Asks for the channels on the shard that pass the filter, and the number of subscribers.
    ListChannels(ChannelFilter, mpsc::UnboundedSender<(String, u32)>),
}

impl ShardMessage {
    /// About how much memory it takes while it waits.
    fn size(&self) -> usize {
        match self {
            Self::Broadcast(broadcast) => broadcast.size(),
            Self::Request(_, message, _) => size_of::<Self>() + message.len(),
            _ => size_of::<Self>(),
        }
    }
}

/// What a shard tells the others about itself.
#[derive(Default)]
struct Load {
    waiting_bytes: AtomicUsize,
    connections: AtomicU32,
    stats: Arc<Stats>,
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

    pub fn stats(&self) -> &Arc<Stats> {
        &self.load.stats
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
