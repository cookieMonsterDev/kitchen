//! The messages of channels and users, as nodes send them to each other.

use std::sync::atomic::Ordering::SeqCst;

use bytes::Bytes;
use prost::Message as _;
use redis::Msg;
use tokio::sync::mpsc;

use super::{
    Down, Redis, activity, keys::Topic, link::Session, notes::Asked, queue::Queue, status::Seen,
};
use crate::{
    node::{Feed, Node, activity_channel},
    protocol::{ClientInfo, Publication, Push, StreamPosition},
};

/// The first letters of the messages of channels, by what comes after the position.
pub const PUBLICATION: &str = "p";
const JOIN: &str = "j";
const LEAVE: &str = "l";
const ACTIVITY: &str = "a";

impl Redis {
    /// Handles the messages of the topics one after the other.
    pub async fn handle(
        &self,
        node: &Node,
        session: &Session,
        queue: &Queue,
        mut messages: mpsc::UnboundedReceiver<Msg>,
        asked: mpsc::Sender<Asked>,
    ) -> Result<(), Down> {
        while let Some(message) = messages.recv().await {
            node.admit().await;
            queue.took(&message);
            let payload = &session.check(message.get_payload::<Bytes>())?;
            match session.keys.read_topic(message.get_channel_name()) {
                Some(Topic::Channel(channel)) => {
                    self.receive(node, channel, payload).await?;
                }
                Some(Topic::User(user)) => self.receive_status(node, user, payload),
                Some(Topic::Node(_) | Topic::EveryNode) => {
                    self.take_note(node, session, payload, &asked)
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Passes a message of a channel on to its subscribers on this node.
    async fn receive(&self, node: &Node, channel: &str, payload: &Bytes) -> Result<(), Down> {
        let Some((kind, position, rest)) = read_message(payload) else {
            return Ok(());
        };
        let send = |push| node.broadcast(channel, push, position.clone());
        match kind {
            PUBLICATION => {
                let Ok(publication) = Publication::decode(rest) else {
                    return Ok(());
                };
                // The node that has published it can have other settings.
                if position.offset == 0 || node.history_of(channel).is_none() {
                    node.broadcast(channel, publication.into(), StreamPosition::default());
                    return Ok(());
                }
                let publication = Publication {
                    offset: position.offset,
                    ..publication
                };
                let gap = self
                    .topics
                    .receive(channel, &position, || send(publication.into()));
                if let Some(since) = gap
                    && let Some(namespace) = node.history_of(channel)
                {
                    let max_bytes = node.config.limits.waiting_bytes.get();
                    let since = Some(&since);
                    let found = self.recover(channel, namespace, since, max_bytes).await?;
                    self.repair(node, channel, since, found);
                }
            }
            JOIN | LEAVE => {
                let Ok(client) = ClientInfo::decode(rest) else {
                    return Ok(());
                };
                send(match kind {
                    JOIN => Push::join(client),
                    _ => Push::leave(client),
                });
            }
            ACTIVITY => {
                if let Some(Feed::Activity(followed)) = node.feed(channel)
                    && let Ok(namespace) = node.namespace(followed)
                    // The epoch has the name of the node.
                    && let Ok(from) = position.epoch.parse()
                {
                    self.topics.if_open(Topic::Channel(channel), || {
                        activity::change(&self.view, followed, namespace, from, &rest);
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Replaces what this node knows about the activity in a channel.
    pub fn replace_activity(&self, node: &Node, channel: &str, state: &[u8]) {
        let Ok(namespace) = node.namespace(channel) else {
            return;
        };
        let feed = activity_channel(channel);
        self.topics.open(Topic::Channel(&feed), || {
            activity::replace(&self.view, channel, namespace, state);
            // Whoever waits for the topic gets the state as the followers know it.
            self.view.tell_now(channel, |channel, number, changes| {
                node.tell_activity(channel, number, changes);
            });
        });
    }

    pub fn receive_status(&self, node: &Node, user: &str, seen: &[u8]) {
        let tell = |seen: &Seen| self.tell_status(node, user, seen);
        self.topics.see(user, Seen::read(seen), tell);
    }

    /// Learns that others may no longer know the status of a user, or may know it again.
    pub fn receive_hidden(&self, node: &Node, user: &str, is_hidden: bool) {
        node.statuses.remember_hidden(user, is_hidden);
        if is_hidden {
            let tell = |seen: &Seen| self.tell_status(node, user, seen);
            self.topics.hide(user, tell);
        }
    }

    fn tell_status(&self, node: &Node, user: &str, seen: &Seen) {
        let number = self.status_number.fetch_add(1, SeqCst) + 1;
        node.tell_status(user, number, &seen.status());
    }

    /// Tells the subscribers on all nodes that a client has joined or left the channel.
    pub async fn announce(&self, channel: &str, client: &ClientInfo, has_joined: bool) {
        let Ok(session) = self.link.session() else {
            return;
        };
        let kind = if has_joined { JOIN } else { LEAVE };
        let message = without_position(kind, &client.encode_to_vec());
        let _ = session.publish(Topic::Channel(channel), message).await;
    }
}

/// A message for the subscribers of a channel that is not in the history.
pub fn without_position(kind: &str, rest: &[u8]) -> Vec<u8> {
    [kind.as_bytes(), b" 0  ", rest].concat()
}

/// Reads a message for the subscribers of a channel: the kind, the offset, the epoch and the rest,
/// with spaces in between.
fn read_message(payload: &Bytes) -> Option<(&str, StreamPosition, Bytes)> {
    let mut parts = payload.splitn(4, |byte| *byte == b' ');
    let mut text = || str::from_utf8(parts.next()?).ok();
    let kind = text()?;
    let offset = text()?.parse().ok()?;
    let epoch = text()?.to_owned();
    let rest = payload.slice_ref(parts.next()?);
    Some((kind, StreamPosition { offset, epoch }, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_can_be_read_again() {
        let message = Bytes::from(without_position(JOIN, b"a b\0"));
        let (kind, position, rest) = read_message(&message).unwrap();
        assert_eq!((kind, &*rest), (JOIN, &b"a b\0"[..]));
        assert_eq!(position, StreamPosition::default());

        let message = Bytes::from_static(b"p 18446744073709551615 qFhv x");
        let (_, position, rest) = read_message(&message).unwrap();
        assert_eq!((position.offset, &*position.epoch), (u64::MAX, "qFhv"));
        assert_eq!(&*rest, b"x");
        for text in ["", "p", "p 1", "p 1 e", "p x e x"] {
            assert!(read_message(&Bytes::from(text)).is_none(), "{text}");
        }
    }
}
