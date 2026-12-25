//! Which connections of a shard get the messages of a channel.

use std::{collections::HashMap, mem, rc::Rc, sync::Arc};

use slab::Slab;

use super::connection::Connection;
use crate::{
    codes::Disconnect,
    frame::Wire,
    node::{Broadcast, Loss},
};

/// The channels with subscribers on this shard.
#[derive(Default)]
pub struct Channels(HashMap<Arc<str>, Channel>);

#[derive(Default)]
struct Channel {
    groups: Vec<Group>,
    /// The epoch of the history that the positions of the subscribers belong to.
    epoch: String,
    /// In a box, because it only exists for a moment.
    kept: Option<Box<Kept>>,
}

/// The publications that arrive while there are closed subscribers who must not miss any.
#[derive(Default)]
struct Kept {
    /// The number of these subscribers.
    subscribers: usize,
    messages: Vec<Arc<Broadcast>>,
    bytes: usize,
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
    /// A closed one gets nothing, because the client does not know yet that it is subscribed.
    is_open: bool,
    /// Whether [`Kept`] has everything that it misses while it is closed.
    needs_kept: bool,
    /// Whether it gets nothing more, because the subscription is about to end.
    is_over: bool,
}

/// What a subscriber wants to know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interest {
    pub takes_joins: bool,
    /// Whether the client keeps its position in the history, and so must not miss a publication
    /// without being told.
    pub is_positioned: bool,
}

/// The offset of a subscriber who gets no publications. An open one has missed something and is told
/// soon, or its subscription is about to end.
const NONE: u64 = u64::MAX;

/// Bytes that are kept for the closed subscribers of a channel.
const MAX_KEPT_BYTES: usize = 1024 * 1024;

impl Channels {
    /// The shared name of a channel that has subscribers.
    pub fn name(&self, channel: &str) -> Option<Arc<str>> {
        let (name, _) = self.0.get_key_value(channel)?;
        Some(Arc::clone(name))
    }

    /// Adds a closed subscriber, and returns its place. A positioned one also needs
    /// [`Self::set_position`] before [`Self::open`].
    pub fn add(
        &mut self,
        channel: &Arc<str>,
        connection: &Rc<Connection>,
        interest: Interest,
    ) -> usize {
        let channel = self.0.entry(Arc::clone(channel)).or_default();
        if interest.is_positioned {
            channel.keep();
        }
        channel.group(connection.wire).insert(Subscriber {
            connection: Rc::clone(connection),
            after: interest.first_after(),
            interest,
            is_open: false,
            needs_kept: interest.is_positioned,
            is_over: false,
        })
    }

    /// Makes a subscriber that has missed something a closed one again, as after [`Self::add`].
    pub fn close(&mut self, channel: &str, (wire, place): (Wire, usize)) {
        let Some(channel) = self.0.get_mut(channel) else {
            return;
        };
        let subscriber = channel.group(wire).get_mut(place);
        let Some(subscriber) = subscriber.filter(|subscriber| !subscriber.is_over) else {
            return;
        };
        let interest = subscriber.interest;
        subscriber.after = interest.first_after();
        subscriber.is_open = false;
        let was_kept = mem::replace(&mut subscriber.needs_kept, interest.is_positioned);
        if interest.is_positioned && !was_kept {
            channel.keep();
        }
    }

    /// Lets a subscriber have what arrives from now on, and what has arrived since its position.
    /// Returns whether that was everything. The client has to know before that it is subscribed.
    pub fn open(&mut self, channel: &str, (wire, place): (Wire, usize)) -> bool {
        let Some(channel) = self.0.get_mut(channel) else {
            return true;
        };
        let Some(subscriber) = channel.group(wire).get_mut(place) else {
            return true;
        };
        subscriber.is_open = true;
        let (connection, after) = (Rc::clone(&subscriber.connection), subscriber.after);
        let was_kept = mem::take(&mut subscriber.needs_kept);
        let mut is_complete = was_kept || !subscriber.interest.is_positioned || after == NONE;
        if was_kept && let Some(kept) = &channel.kept {
            let missed = kept.messages.iter();
            let mut missed = missed.filter(|message| message.position.offset > after);
            is_complete = missed
                .clone()
                .all(|message| message.position.epoch == channel.epoch);
            if is_complete {
                missed.all(|message| send(&connection, message));
            }
            channel.release();
        }
        if !is_complete && let Some(subscriber) = channel.group(wire).get_mut(place) {
            // Later messages would hide from the client that others are missing.
            subscriber.after = NONE;
        }
        is_complete
    }

    /// Lets a subscriber have nothing more, before [`Self::remove`] can be called.
    pub fn silence(&mut self, channel: &str, (wire, place): (Wire, usize)) {
        let channel = self.0.get_mut(channel);
        if let Some(subscriber) = channel.and_then(|channel| channel.group(wire).get_mut(place)) {
            subscriber.after = NONE;
            subscriber.is_over = true;
        }
    }

    /// What a subscriber wants to know, or `None` if it was [silenced](Self::silence).
    pub fn interest(&self, channel: &str, (wire, place): (Wire, usize)) -> Option<Interest> {
        let mut groups = self.0.get(channel)?.groups.iter();
        let group = groups.find(|group| group.wire == wire)?;
        let subscriber = group.subscribers.get(place)?;
        (!subscriber.is_over).then_some(subscriber.interest)
    }

    /// Returns whether this was the last subscriber of the channel.
    pub fn remove(&mut self, channel: &str, wire: Wire, place: usize) -> bool {
        let Some(subscribers) = self.0.get_mut(channel) else {
            return false;
        };
        let group = subscribers.group(wire);
        let subscriber = group.remove(place);
        if group.is_empty() {
            subscribers.groups.retain(|group| group.wire != wire);
        }
        if subscriber.needs_kept {
            subscribers.release();
        }
        let is_last = subscribers.groups.is_empty();
        if is_last {
            self.0.remove(channel);
        }
        is_last
    }

    /// Says that a positioned subscriber needs the publications after `offset`. Returns those whose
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
        if let Some(subscriber) = channel.group(wire).get_mut(place)
            && !subscriber.is_over
        {
            subscriber.after = offset;
        }
        outdated
    }

    /// Queues a message for the subscribers of `channel` that want it, and calls `then` for each.
    /// Returns those that cannot get it, because their positions belong to another epoch.
    pub fn broadcast(
        &mut self,
        channel: &str,
        broadcast: &Arc<Broadcast>,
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
        if position.offset > 0
            && let Some(kept) = &mut channel.kept
            && !kept.add(broadcast)
        {
            channel.lose_kept();
        }
        let is_join = broadcast.is_join_or_leave();
        // What is not in the history is for everybody who gets anything.
        let offset = if position.offset == 0 {
            NONE
        } else {
            position.offset
        };
        for group in &channel.groups {
            let wanted = group.subscribers.iter().filter(|(_, subscriber)| {
                subscriber.is_open
                    && offset > subscriber.after
                    && (subscriber.interest.takes_joins || !is_join)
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

    /// Says that messages of the channel are missing. Returns the open subscribers that want them and
    /// have not missed something before. Those that are not open yet learn it when they are. They have
    /// not missed joins, because they get none before that.
    pub fn lose(&mut self, channel: &str, loss: Loss) -> Vec<Rc<Connection>> {
        let Some(channel) = self.0.get_mut(channel) else {
            return Vec::new();
        };
        if loss == Loss::Everything {
            channel.lose_kept();
        }
        let subscribers = channel.subscribers();
        subscribers
            .filter(|subscriber| {
                let wants_it = loss == Loss::Everything || subscriber.interest.takes_joins;
                subscriber.is_open && subscriber.after != NONE && wants_it
            })
            .map(|subscriber| {
                subscriber.after = NONE;
                Rc::clone(&subscriber.connection)
            })
            .collect()
    }

    /// The channels with the numbers of their subscribers.
    pub fn iter(&self) -> impl Iterator<Item = (&str, u32)> {
        self.0.iter().map(|(name, channel)| {
            let subscribers = channel.groups.iter().map(|group| group.subscribers.len());
            (&**name, subscribers.sum::<usize>() as u32)
        })
    }
}

/// Queues one message for one subscriber. Returns whether the connection can have it.
fn send(connection: &Connection, broadcast: &Broadcast) -> bool {
    let Ok(frame) = broadcast.frame(connection.wire) else {
        connection.close(&Disconnect::INAPPROPRIATE_PROTOCOL);
        return false;
    };
    connection.queue(Rc::new(frame));
    true
}

impl Interest {
    /// The offset after which a new subscriber gets publications, before it has a position.
    fn first_after(self) -> u64 {
        if self.is_positioned { NONE } else { 0 }
    }
}

impl Kept {
    /// Returns whether there is room for the message.
    fn add(&mut self, broadcast: &Arc<Broadcast>) -> bool {
        self.bytes += broadcast.size();
        self.messages.push(Arc::clone(broadcast));
        self.bytes <= MAX_KEPT_BYTES
    }
}

impl Channel {
    /// Keeps what arrives from now on for one more closed subscriber.
    fn keep(&mut self) {
        self.kept.get_or_insert_default().subscribers += 1;
    }

    /// Forgets what was kept so far, which the subscribers that need it learn when they are opened.
    /// Those that are closed from now on have not missed it.
    fn lose_kept(&mut self) {
        if self.kept.take().is_some() {
            self.subscribers()
                .for_each(|subscriber| subscriber.needs_kept = false);
        }
    }

    /// Ends the need of one closed subscriber for what is kept.
    fn release(&mut self) {
        self.kept = self.kept.take().filter(|kept| kept.subscribers > 1);
        if let Some(kept) = &mut self.kept {
            kept.subscribers -= 1;
        }
    }

    fn subscribers(&mut self) -> impl Iterator<Item = &mut Subscriber> {
        let groups = self.groups.iter_mut();
        groups.flat_map(|group| {
            group
                .subscribers
                .iter_mut()
                .map(|(_, subscriber)| subscriber)
        })
    }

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
        self.subscribers()
            .filter(|subscriber| subscriber.interest.is_positioned && subscriber.after != NONE)
            .map(|subscriber| {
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

    fn publication(offset: u64, epoch: &str) -> Arc<Broadcast> {
        with_data(Bytes::from_static(b"1"), offset, epoch)
    }

    fn with_data(data: Bytes, offset: u64, epoch: &str) -> Arc<Broadcast> {
        let publication = Publication {
            data,
            offset,
            ..Publication::default()
        };
        let epoch = epoch.to_owned();
        let position = StreamPosition { offset, epoch };
        Arc::new(Broadcast::new(CHANNEL, publication.into(), position))
    }

    /// Adds an open subscriber.
    fn add(channels: &mut Channels, connection: &Rc<Connection>, interest: Interest) -> usize {
        let place = channels.add(&Arc::from(CHANNEL), connection, interest);
        assert!(channels.open(CHANNEL, (connection.wire, place)));
        place
    }

    const POSITIONED: Interest = Interest {
        takes_joins: false,
        is_positioned: true,
    };

    /// The places of the connections that get the message, and of those whose position is lost.
    fn broadcast(channels: &mut Channels, broadcast: &Arc<Broadcast>) -> (Vec<usize>, Vec<usize>) {
        let mut receivers = Vec::new();
        let receive = |connection: &Rc<Connection>| receivers.push(connection.place);
        let outdated = channels.broadcast(CHANNEL, broadcast, receive);
        let outdated = outdated.iter().map(|connection| connection.place);
        (receivers, outdated.collect())
    }

    #[test]
    fn a_closed_subscriber_gets_later_what_came_after_its_position() {
        run_on_a_shard(async {
            let mut channels = Channels::default();
            let (closed, other) = (connection(1).await, connection(2).await);
            let subscriber = |place| (Wire::WebSocketJson, place);
            let name = Arc::from(CHANNEL);
            let place = channels.add(&name, &closed, POSITIONED);
            add(&mut channels, &other, Interest::default());
            let queued = || closed.stats.sent_messages.get();

            for offset in 3..=6 {
                let result = broadcast(&mut channels, &publication(offset, "a"));
                assert_eq!(result, (vec![2], vec![]));
            }
            // The reply to the client has everything up to here.
            channels.set_position(CHANNEL, subscriber(place), 4, "a");
            broadcast(&mut channels, &publication(7, "a"));
            assert_eq!(queued(), 0);
            assert!(channels.open(CHANNEL, subscriber(place)));
            assert_eq!(queued(), 3);
            assert!(channels.0[CHANNEL].kept.is_none());
            let result = broadcast(&mut channels, &publication(8, "a"));
            assert_eq!(result, (vec![1, 2], vec![]));

            // What cannot be kept, or belongs to another history, is lost.
            let large = Bytes::from(vec![b'1'; MAX_KEPT_BYTES]);
            for lost in [with_data(large, 9, "a"), publication(1, "b")] {
                let place = channels.add(&name, &closed, POSITIONED);
                broadcast(&mut channels, &lost);
                channels.set_position(CHANNEL, subscriber(place), 0, "a");
                assert!(!channels.open(CHANNEL, subscriber(place)));
                channels.remove(CHANNEL, Wire::WebSocketJson, place);
            }

            // Its subscription has ended before it has begun.
            let place = channels.add(&name, &closed, POSITIONED);
            channels.silence(CHANNEL, subscriber(place));
            channels.set_position(CHANNEL, subscriber(place), 1, "c");
            let result = broadcast(&mut channels, &publication(2, "c"));
            assert_eq!(result, (vec![2], vec![]));
            let queued_before = queued();
            assert!(channels.open(CHANNEL, subscriber(place)));
            let result = broadcast(&mut channels, &publication(3, "c"));
            assert_eq!((result, queued()), ((vec![2], vec![]), queued_before));
            channels.remove(CHANNEL, Wire::WebSocketJson, place);

            // Somebody who gives up does not need it either.
            let first = channels.add(&name, &closed, POSITIONED);
            let second = channels.add(&name, &closed, POSITIONED);
            channels.remove(CHANNEL, Wire::WebSocketJson, first);
            assert!(channels.0[CHANNEL].kept.is_some());
            channels.remove(CHANNEL, Wire::WebSocketJson, second);
            assert!(channels.0[CHANNEL].kept.is_none());
        });
    }

    /// Otherwise one client that connects at the wrong moment would do harm to all others.
    #[test]
    fn a_subscriber_that_begins_anew_does_not_need_what_was_lost_before() {
        run_on_a_shard(async {
            let mut channels = Channels::default();
            let subscriber = |place| (Wire::WebSocketJson, place);
            let (first, second) = (connection(1).await, connection(2).await);
            let place = subscriber(add(&mut channels, &first, POSITIONED));
            channels.set_position(CHANNEL, place, 1, "a");
            let closed = subscriber(channels.add(&Arc::from(CHANNEL), &second, POSITIONED));
            let lose = |channels: &mut Channels| {
                let outdated = channels.lose(CHANNEL, Loss::Everything);
                let outdated = outdated.iter().map(|connection| connection.place);
                outdated.collect::<Vec<_>>()
            };
            assert_eq!(lose(&mut channels), [1]);
            assert_eq!(lose(&mut channels), [0; 0], "it is told once");
            let result = broadcast(&mut channels, &publication(3, "a"));
            assert_eq!(result, (vec![], vec![]));

            channels.close(CHANNEL, place);
            broadcast(&mut channels, &publication(4, "a"));
            channels.set_position(CHANNEL, place, 3, "a");
            assert!(channels.open(CHANNEL, place));
            assert_eq!(first.stats.sent_messages.get(), 1);
            channels.set_position(CHANNEL, closed, 1, "a");
            assert!(!channels.open(CHANNEL, closed));
            // A later message would hide from the other one that some are missing.
            let result = broadcast(&mut channels, &publication(5, "a"));
            assert_eq!(result, (vec![1], vec![]));

            // Its subscription ends while it begins anew, or before.
            assert_eq!(lose(&mut channels), [1]);
            channels.close(CHANNEL, place);
            assert!(channels.interest(CHANNEL, place).is_some());
            channels.silence(CHANNEL, place);
            assert!(channels.interest(CHANNEL, place).is_none());
            channels.close(CHANNEL, place);
            channels.set_position(CHANNEL, place, 5, "a");
            assert!(channels.open(CHANNEL, place));
            let result = broadcast(&mut channels, &publication(6, "a"));
            assert_eq!(result, (vec![], vec![]));
            assert!(channels.0[CHANNEL].kept.is_none());
        });
    }

    #[test]
    fn a_positioned_subscriber_gets_each_publication_once() {
        run_on_a_shard(async {
            let mut channels = Channels::default();
            let name = Arc::from(CHANNEL);
            let place = channels.add(&name, &connection(1).await, POSITIONED);
            add(&mut channels, &connection(2).await, Interest::default());

            // It has not read the history yet, which will have this one.
            let result = broadcast(&mut channels, &publication(4, "a"));
            assert_eq!(result, (vec![2], vec![]));
            let subscriber = (Wire::WebSocketJson, place);
            let outdated = channels.set_position(CHANNEL, subscriber, 5, "a");
            assert!(outdated.is_empty());
            assert!(channels.open(CHANNEL, subscriber));
            // This one is in the history too, but the message to the shard took longer.
            let result = broadcast(&mut channels, &publication(5, "a"));
            assert_eq!(result, (vec![2], vec![]));
            let result = broadcast(&mut channels, &publication(6, "a"));
            assert_eq!(result, (vec![1, 2], vec![]));
            let without_history = publication(0, "");
            assert_eq!(broadcast(&mut channels, &without_history).0, [1, 2]);
            let leave = Push {
                leave: Some(Default::default()),
                ..Push::default()
            };
            let leave = Broadcast::new(CHANNEL, leave, StreamPosition::default());
            assert_eq!(broadcast(&mut channels, &Arc::new(leave)).0, [0; 0]);
        });
    }

    #[test]
    fn another_epoch_ends_the_positions_of_the_last_one() {
        run_on_a_shard(async {
            let mut channels = Channels::default();
            let first = add(&mut channels, &connection(1).await, POSITIONED);
            channels.set_position(CHANNEL, (Wire::WebSocketJson, first), 7, "a");
            add(&mut channels, &connection(2).await, Interest::default());

            let result = broadcast(&mut channels, &publication(1, "b"));
            assert_eq!(result, (vec![2], vec![1]));
            // Only once.
            let result = broadcast(&mut channels, &publication(2, "b"));
            assert_eq!(result, (vec![2], vec![]));

            // A new subscriber can be the first to see the epoch, too.
            let third = add(&mut channels, &connection(3).await, POSITIONED);
            channels.set_position(CHANNEL, (Wire::WebSocketJson, third), 2, "b");
            let fourth = add(&mut channels, &connection(4).await, POSITIONED);
            let subscriber = (Wire::WebSocketJson, fourth);
            let outdated = channels.set_position(CHANNEL, subscriber, 1, "c");
            let outdated: Vec<_> = outdated.iter().map(|connection| connection.place).collect();
            assert_eq!(outdated, [3]);
            let result = broadcast(&mut channels, &publication(2, "c"));
            assert_eq!(result, (vec![2, 4], vec![]));
        });
    }
}
