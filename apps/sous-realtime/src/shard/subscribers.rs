//! Which connections of a shard get the messages of a channel.

use std::{collections::HashMap, rc::Rc, sync::Arc};

use slab::Slab;

use super::connection::Connection;
use crate::{codes::Disconnect, frame::Wire, node::Broadcast};

/// The channels with subscribers on this shard.
#[derive(Default)]
pub struct Channels(HashMap<Arc<str>, Channel>);

#[derive(Default)]
struct Channel {
    groups: Vec<Group>,
    /// The epoch of the history that the positions of the subscribers belong to.
    epoch: String,
}

/// Subscribers that get the same bytes.
struct Group {
    wire: Wire,
    subscribers: Slab<Subscriber>,
}

struct Subscriber {
    connection: Rc<Connection>,
    /// Publications up to this offset are not for this subscriber.
    after: u64,
    interest: Interest,
}

/// What a subscriber wants to know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interest {
    pub takes_joins: bool,
    /// Whether the client keeps its position in the history, and so must not miss a publication
    /// without being told.
    pub is_positioned: bool,
}

/// The offset of a subscriber who gets no publications.
const NONE: u64 = u64::MAX;

impl Channels {
    /// The shared name of a channel that has subscribers.
    pub fn name(&self, channel: &str) -> Option<Arc<str>> {
        let (name, _) = self.0.get_key_value(channel)?;
        Some(Arc::clone(name))
    }

    /// Adds a subscriber, and returns its place. A positioned one gets no publications until
    /// [`Self::set_position`].
    pub fn add(
        &mut self,
        channel: &Arc<str>,
        connection: &Rc<Connection>,
        interest: Interest,
    ) -> usize {
        let channel = self.0.entry(Arc::clone(channel)).or_default();
        channel.group(connection.wire).insert(Subscriber {
            connection: Rc::clone(connection),
            after: if interest.is_positioned { NONE } else { 0 },
            interest,
        })
    }

    /// Returns whether this was the last subscriber of the channel.
    pub fn remove(&mut self, channel: &str, wire: Wire, place: usize) -> bool {
        let Some(subscribers) = self.0.get_mut(channel) else {
            return false;
        };
        let group = subscribers.group(wire);
        group.remove(place);
        if group.is_empty() {
            subscribers.groups.retain(|group| group.wire != wire);
        }
        let is_last = subscribers.groups.is_empty();
        if is_last {
            self.0.remove(channel);
        }
        is_last
    }

    /// Lets a positioned subscriber have the publications after `offset`. Returns those whose
    /// positions belong to another epoch.
    pub fn set_position(
        &mut self,
        channel: &str,
        (wire, place): (Wire, usize),
        offset: u64,
        epoch: &str,
    ) -> Vec<Rc<Connection>> {
        let Some(channel) = self.0.get_mut(channel) else {
            return Vec::new();
        };
        let outdated = channel.set_epoch(epoch);
        if let Some(subscriber) = channel.group(wire).get_mut(place) {
            subscriber.after = offset;
        }
        outdated
    }

    /// Queues a message for the subscribers of `channel` that want it, and calls `then` for each.
    /// Returns those that cannot get it, because their positions belong to another epoch.
    pub fn broadcast(
        &mut self,
        channel: &str,
        broadcast: &Broadcast,
        mut then: impl FnMut(&Rc<Connection>),
    ) -> Vec<Rc<Connection>> {
        let Some(channel) = self.0.get_mut(channel) else {
            return Vec::new();
        };
        let position = &broadcast.position;
        let outdated = if position.offset > 0 && position.epoch != channel.epoch {
            channel.set_epoch(&position.epoch)
        } else {
            Vec::new()
        };
        let is_join = broadcast.is_join_or_leave();
        // What is not in the history is for everybody who gets anything.
        let offset = if position.offset == 0 {
            NONE
        } else {
            position.offset
        };
        for group in &channel.groups {
            let wanted = group.subscribers.iter().filter(|(_, subscriber)| {
                offset > subscriber.after && (subscriber.interest.takes_joins || !is_join)
            });
            let mut frame = None;
            for (_, subscriber) in wanted {
                let connection = &subscriber.connection;
                let frame =
                    frame.get_or_insert_with(|| broadcast.frame(group.wire).map(Rc::new).ok());
                match frame {
                    Some(frame) => {
                        connection.queue(Rc::clone(frame));
                        then(connection);
                    }
                    None => connection.close(&Disconnect::INAPPROPRIATE_PROTOCOL),
                }
            }
        }
        outdated
    }

    /// The channels with the numbers of their subscribers.
    pub fn iter(&self) -> impl Iterator<Item = (&str, u32)> {
        self.0.iter().map(|(name, channel)| {
            let subscribers = channel.groups.iter().map(|group| group.subscribers.len());
            (&**name, subscribers.sum::<usize>() as u32)
        })
    }
}

impl Channel {
    fn group(&mut self, wire: Wire) -> &mut Slab<Subscriber> {
        let position = self.groups.iter().position(|group| group.wire == wire);
        let position = position.unwrap_or_else(|| {
            // Most channels only ever have one.
            self.groups.reserve_exact(1);
            self.groups.push(Group {
                wire,
                subscribers: Slab::new(),
            });
            self.groups.len() - 1
        });
        &mut self.groups[position].subscribers
    }

    /// Returns the subscribers whose positions belong to an earlier epoch. They get no more
    /// publications.
    fn set_epoch(&mut self, epoch: &str) -> Vec<Rc<Connection>> {
        if self.epoch == epoch {
            return Vec::new();
        }
        epoch.clone_into(&mut self.epoch);
        let subscribers = self
            .groups
            .iter_mut()
            .flat_map(|group| &mut group.subscribers);
        subscribers
            .filter(|(_, subscriber)| subscriber.interest.is_positioned && subscriber.after != NONE)
            .map(|(_, subscriber)| {
                subscriber.after = NONE;
                Rc::clone(&subscriber.connection)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::{
        super::{
            connection::Link,
            tests::{run_on_a_shard, sockets},
        },
        *,
    };
    use crate::{
        backend::ClientHeaders,
        protocol::{Publication, Push, StreamPosition},
    };

    const CHANNEL: &str = "news";

    async fn connection(place: usize) -> Rc<Connection> {
        let (_, writer) = sockets().await.0.into_split();
        Rc::new(Connection::new(
            Link::Socket(writer),
            Wire::WebSocketJson,
            ClientHeaders::default(),
            place,
            1024,
            Arc::default(),
        ))
    }

    fn publication(offset: u64, epoch: &str) -> Broadcast {
        let publication = Publication {
            data: Bytes::from_static(b"1"),
            offset,
            ..Publication::default()
        };
        let epoch = epoch.to_owned();
        Broadcast::new(
            CHANNEL,
            publication.into(),
            StreamPosition { offset, epoch },
        )
    }

    /// The places of the connections that get the message, and of those whose position is lost.
    fn broadcast(channels: &mut Channels, broadcast: &Broadcast) -> (Vec<usize>, Vec<usize>) {
        let mut receivers = Vec::new();
        let receive = |connection: &Rc<Connection>| receivers.push(connection.place);
        let outdated = channels.broadcast(CHANNEL, broadcast, receive);
        let outdated = outdated.iter().map(|connection| connection.place);
        (receivers, outdated.collect())
    }

    #[test]
    fn a_positioned_subscriber_gets_each_publication_once() {
        run_on_a_shard(async {
            let mut channels = Channels::default();
            let name = Arc::from(CHANNEL);
            let interest = Interest {
                takes_joins: false,
                is_positioned: true,
            };
            let positioned = channels.add(&name, &connection(1).await, interest);
            channels.add(&name, &connection(2).await, Interest::default());

            // It has not read the history yet, which will have this one.
            let result = broadcast(&mut channels, &publication(4, "a"));
            assert_eq!(result, (vec![2], vec![]));
            let subscriber = (Wire::WebSocketJson, positioned);
            assert!(
                channels
                    .set_position(CHANNEL, subscriber, 5, "a")
                    .is_empty()
            );
            // This one is in the history too, but the message to the shard took longer.
            let result = broadcast(&mut channels, &publication(5, "a"));
            assert_eq!(result, (vec![2], vec![]));
            let result = broadcast(&mut channels, &publication(6, "a"));
            assert_eq!(result, (vec![1, 2], vec![]));
            let without_history = publication(0, "");
            assert_eq!(broadcast(&mut channels, &without_history).0, [1, 2]);
            let leave = Broadcast::new(
                CHANNEL,
                Push {
                    leave: Some(Default::default()),
                    ..Push::default()
                },
                StreamPosition::default(),
            );
            assert_eq!(broadcast(&mut channels, &leave).0, [0; 0]);
        });
    }

    #[test]
    fn another_epoch_ends_the_positions_of_the_last_one() {
        run_on_a_shard(async {
            let mut channels = Channels::default();
            let name = Arc::from(CHANNEL);
            let interest = Interest {
                takes_joins: false,
                is_positioned: true,
            };
            let first = channels.add(&name, &connection(1).await, interest);
            channels.set_position(CHANNEL, (Wire::WebSocketJson, first), 7, "a");
            channels.add(&name, &connection(2).await, Interest::default());

            let result = broadcast(&mut channels, &publication(1, "b"));
            assert_eq!(result, (vec![2], vec![1]));
            // Only once.
            let result = broadcast(&mut channels, &publication(2, "b"));
            assert_eq!(result, (vec![2], vec![]));

            // A new subscriber can be the first to see the epoch, too.
            let third = channels.add(&name, &connection(3).await, interest);
            channels.set_position(CHANNEL, (Wire::WebSocketJson, third), 2, "b");
            let fourth = channels.add(&name, &connection(4).await, interest);
            let subscriber = (Wire::WebSocketJson, fourth);
            let outdated = channels.set_position(CHANNEL, subscriber, 1, "c");
            let outdated: Vec<_> = outdated.iter().map(|connection| connection.place).collect();
            assert_eq!(outdated, [3]);
            let result = broadcast(&mut channels, &publication(2, "c"));
            assert_eq!(result, (vec![2, 4], vec![]));
        });
    }
}
