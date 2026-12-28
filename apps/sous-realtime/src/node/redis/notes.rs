//! What nodes tell and ask each other, besides the messages of channels.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::{
    spawn,
    sync::{Semaphore, SemaphorePermit, mpsc},
    time::timeout,
};
use uuid::Uuid;

use super::{Down, Redis, keys::Topic, link::Session, scripts::TELL_NODES};
use crate::{
    node::{ChannelPattern, Control, Node},
    shard::SessionId,
};

/// Time for the answers of other nodes.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// Inquiries that can wait for their answer. The node does not answer more.
pub const MAX_INQUIRIES: usize = 1000;

/// Inquiries that are answered at the same time. Most of the time they wait for a shard or for Redis.
const MAX_ANSWERS: usize = 100;

/// Long answers go in parts of this size, so that they do not take the place of other messages.
const PART_BYTES: usize = 256 * 1024;

/// How much memory messages for clients of other nodes may take while they are on the way, and how
/// much each takes besides its contents. Anybody can send one.
const MAX_PASSED_ON_BYTES: usize = 4 * 1024 * 1024;
const PASSED_ON_BYTES: usize = 4 * 1024;

/// The start of a message for a node. The rest of the message comes after a line break.
#[derive(Debug, Serialize, Deserialize)]
pub enum Note {
    /// The rest is everything that goes on in the channel.
    Activity { channel: String },
    /// The rest is what watchers know about the user.
    Status { user: String },
    /// Whether others may not know the status of the user from now on. A script sends it.
    Hidden { user: String, is_hidden: bool },
    /// Something for the connections of a user. The answer says that those on the node know of it.
    Control {
        number: u64,
        asked_by: Uuid,
        control: Control,
    },
    Inquiry {
        number: u64,
        asked_by: Uuid,
        inquiry: Inquiry,
    },
    /// The rest is the answer of a node, or a part of it.
    Answer {
        number: u64,
        /// The name of the node in its session.
        from: String,
        is_last: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Inquiry {
    /// Which channels with subscribers fit, and how many subscribers have these? The answer is an
    /// object as JSON.
    Channels(ChannelPattern),
    /// Is there a client with this session? It gets the rest of the message then. The answer is a
    /// boolean as JSON.
    PassOn { session: String },
}

/// An inquiry that this node has to answer.
pub struct Asked {
    number: u64,
    asked_by: Uuid,
    inquiry: Inquiry,
    rest: Bytes,
}

/// The answers for which this node waits.
pub struct Inquiries {
    last_number: AtomicU64,
    waiting: Mutex<HashMap<u64, mpsc::UnboundedSender<Part>>>,
    passed_on_bytes: Semaphore,
}

/// A part of an answer.
struct Part {
    from: String,
    is_last: bool,
    bytes: Bytes,
}

impl Default for Inquiries {
    fn default() -> Self {
        Self {
            last_number: AtomicU64::default(),
            waiting: Mutex::default(),
            passed_on_bytes: Semaphore::new(MAX_PASSED_ON_BYTES),
        }
    }
}

impl Inquiries {
    /// Reserves memory for a message on its way to another node. Fails when too much is in use.
    fn reserve(&self, message: &[u8]) -> Result<SemaphorePermit<'_>, Down> {
        let bytes = (message.len() + PASSED_ON_BYTES).min(MAX_PASSED_ON_BYTES);
        let reserved = self.passed_on_bytes.try_acquire_many(bytes as u32);
        reserved.map_err(|_| Down)
    }

    fn waiting(&self) -> MutexGuard<'_, HashMap<u64, mpsc::UnboundedSender<Part>>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Waits for the answers to an inquiry.
struct Pending<'a> {
    inquiries: &'a Inquiries,
    number: u64,
    parts: mpsc::UnboundedReceiver<Part>,
}

impl Pending<'_> {
    async fn part(&mut self) -> Result<Part, Down> {
        let part = timeout(ANSWER_TIMEOUT, self.parts.recv()).await;
        part.ok().flatten().ok_or(Down)
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.inquiries.waiting().remove(&self.number);
    }
}

impl Note {
    /// Reads a message.
    fn read(message: &Bytes) -> Option<(Self, Bytes)> {
        let end = message.iter().position(|byte| *byte == b'\n')?;
        let note = serde_json::from_slice(&message[..end]).ok()?;
        Some((note, message.slice(end + 1..)))
    }

    pub fn start(&self) -> Vec<u8> {
        self.message(&[])
    }

    fn message(&self, rest: &[u8]) -> Vec<u8> {
        let mut message = serde_json::to_vec(self).expect("texts and numbers can be JSON");
        message.push(b'\n');
        message.extend_from_slice(rest);
        message
    }
}

impl Redis {
    /// Lets the connections of a user on every node do something, also on this one. Fails when the
    /// connections of a node may not know of it.
    pub async fn control(&self, own_id: Uuid, control: Control) -> Result<(), Down> {
        let note = |number| Note::Control {
            number,
            asked_by: own_id,
            control,
        };
        self.ask_all(note).await?;
        Ok(())
    }

    /// The channels with subscribers on each node whose names fit, and the numbers of these.
    pub async fn channels(
        &self,
        own_id: Uuid,
        pattern: ChannelPattern,
    ) -> Result<Vec<BTreeMap<String, u32>>, Down> {
        let note = |number| Note::Inquiry {
            number,
            asked_by: own_id,
            inquiry: Inquiry::Channels(pattern),
        };
        let answers = self.ask_all(note).await?;
        let answers = answers.iter().map(|answer| serde_json::from_slice(answer));
        answers.collect::<Result<_, _>>().map_err(|_| Down)
    }

    /// Asks every node, also this one. `note` gets the number of the inquiry. Fails without the answer
    /// of one of them, since nothing else shows that a node has got it: Redis also counts listeners
    /// that are gone.
    async fn ask_all(&self, note: impl FnOnce(u64) -> Note) -> Result<Vec<Vec<u8>>, Down> {
        let mut pending = self.expect_answers();
        let note = note(pending.number);
        let session = self.link.session()?;
        let mut call = TELL_NODES.call(&[&session.keys.prefix]);
        let is_order = matches!(note, Note::Control { .. });
        let nodes: Vec<String> = session.run(call.arg(note.start()).arg(is_order)).await?;
        if nodes.is_empty() {
            return Err(Down);
        }
        let mut left = nodes.len();
        let answers = nodes.into_iter().map(|node| (node, Vec::new()));
        let mut answers: HashMap<_, _> = answers.collect();
        while left > 0 {
            let part = pending.part().await?;
            // A node that has just come is not in the list.
            let Some(answer) = answers.get_mut(&part.from) else {
                continue;
            };
            answer.extend_from_slice(&part.bytes);
            left -= usize::from(part.is_last);
        }
        Ok(answers.into_values().collect())
    }

    /// Gives a message to the client with this session on another node. Returns whether it is there.
    pub async fn pass_on(
        &self,
        own_id: Uuid,
        node: Uuid,
        client: SessionId,
        message: &[u8],
    ) -> Result<bool, Down> {
        let _reserved = self.inquiries.reserve(message)?;
        let mut pending = self.expect_answers();
        let note = Note::Inquiry {
            number: pending.number,
            asked_by: own_id,
            inquiry: Inquiry::PassOn {
                session: client.to_string(),
            },
        };
        let session = self.link.session()?;
        let message = note.message(message);
        if session.publish(Topic::Node(node), message).await? == 0 {
            return Ok(false);
        }
        let answer = pending.part().await?;
        serde_json::from_slice(&answer.bytes).map_err(|_| Down)
    }

    fn expect_answers(&self) -> Pending<'_> {
        let inquiries = &self.inquiries;
        let number = inquiries.last_number.fetch_add(1, Relaxed);
        let (sender, parts) = mpsc::unbounded_channel();
        inquiries.waiting().insert(number, sender);
        Pending {
            inquiries,
            number,
            parts,
        }
    }

    /// Does what a message for this node asks for. The answers to inquiries take time, and other
    /// messages must not wait for them, so `asked` gets these.
    pub fn take_note(
        &self,
        node: &Node,
        session: &Session,
        message: &Bytes,
        asked: &mpsc::Sender<Asked>,
    ) {
        // Another node can have a newer version.
        let Some((note, rest)) = Note::read(message) else {
            return;
        };
        match note {
            Note::Activity { channel } => self.replace_activity(node, &channel, &rest),
            Note::Status { user } => self.receive_status(node, &user, &rest),
            Note::Hidden { user, is_hidden } => self.receive_hidden(node, &user, is_hidden),
            Note::Control {
                number,
                asked_by,
                control,
            } => {
                // It keeps its place among the messages of channels.
                let taken = node.control_here(control);
                // Clients can make the answers to inquiries slow, so this one does not wait for them.
                let answer = Note::Answer {
                    number,
                    from: session.keys.node.clone(),
                    is_last: true,
                };
                let session = session.clone();
                spawn(async move {
                    taken.await;
                    let topic = Topic::Node(asked_by);
                    session.publish(topic, answer.start()).await
                });
            }
            Note::Inquiry {
                number,
                asked_by,
                inquiry,
            } => {
                // Nobody waits for ever, if there are too many.
                let _ = asked.try_send(Asked {
                    number,
                    asked_by,
                    inquiry,
                    rest,
                });
            }
            Note::Answer {
                number,
                from,
                is_last,
            } => {
                if let Some(sender) = self.inquiries.waiting().get(&number) {
                    let _ = sender.send(Part {
                        from,
                        is_last,
                        bytes: rest,
                    });
                }
            }
        }
    }

    /// Answers other nodes. Messages for the same client go to it in their order.
    pub async fn answer_all(
        &self,
        node: &Node,
        session: &Session,
        mut inquiries: mpsc::Receiver<Asked>,
    ) -> Result<(), Down> {
        stream::poll_fn(|context| inquiries.poll_recv(context))
            .for_each_concurrent(MAX_ANSWERS, |asked| answer(node, session, asked))
            .await;
        Ok(())
    }
}

async fn answer(node: &Node, session: &Session, asked: Asked) {
    let answer = match asked.inquiry {
        Inquiry::Channels(pattern) => serde_json::to_vec(&node.channels_here(pattern).await),
        Inquiry::PassOn { session } => {
            let is_there = match session.parse() {
                Ok(session) => node.pass_on_here(session, asked.rest).await,
                Err(()) => false,
            };
            serde_json::to_vec(&is_there)
        }
    };
    let answer = answer.expect("texts and numbers can be JSON");
    let mut parts = answer.chunks(PART_BYTES).peekable();
    while let Some(part) = parts.next() {
        let note = Note::Answer {
            number: asked.number,
            from: session.keys.node.clone(),
            is_last: parts.peek().is_none(),
        };
        let topic = Topic::Node(asked.asked_by);
        if session.publish(topic, note.message(part)).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_to_other_nodes_take_only_some_memory() {
        let inquiries = Inquiries::default();
        let message = [0; PASSED_ON_BYTES];
        let mut reserved: Vec<_> = (0..)
            .map_while(|_| inquiries.reserve(&message).ok())
            .collect();
        assert_eq!(reserved.len(), MAX_PASSED_ON_BYTES / (2 * PASSED_ON_BYTES));
        reserved.pop();
        drop(inquiries.reserve(&message).unwrap());
        // One can take everything, but not more.
        assert!(inquiries.reserve(&vec![0; MAX_PASSED_ON_BYTES]).is_err());
        reserved.clear();
        assert!(inquiries.reserve(&vec![0; MAX_PASSED_ON_BYTES]).is_ok());
    }
}
