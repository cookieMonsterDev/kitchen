//! A shard serves a part of the connections on a thread of its own. A connection stays on its
//! shard, so the state of both needs no locks.

mod commands;
mod connection;
mod front_door;
mod output;
mod schedule;
mod timers;

use std::{
    cell::RefCell,
    collections::HashMap,
    future::poll_fn,
    io,
    rc::Rc,
    sync::Arc,
    task::{Context, Waker},
    time::Duration,
};

use slab::Slab;
use tokio::{
    net::{TcpListener, TcpStream, tcp::OwnedReadHalf},
    select,
    sync::Notify,
    task::{JoinSet, spawn_local, yield_now},
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    api::Api,
    codes::Disconnect,
    frame::Frame,
    node::{Broadcast, Inbox, Node, ShardIndex, ShardMessage},
    protocol::{Encoding, Reply},
};
use connection::{Connection, Input, Phase, READ_BYTES, Subscription};
use schedule::{Moment, Schedule};
use timers::Timers;

/// Time for a client to receive the reason of its disconnect and to close its side.
const LINGER: Duration = Duration::from_secs(5);

/// Messages that are taken from the inbox at once.
const INBOX_BATCH: usize = 256;

/// Connections that are written to before others get their turn. Messages that arrive in between
/// join the output of the connections that still wait, and so share a write.
const FLUSH_BATCH: usize = 64;

pub struct Shard {
    node: Arc<Node>,
    index: ShardIndex,
    connections: RefCell<Slab<Rc<Connection>>>,
    channels: RefCell<HashMap<Arc<str>, Subscribers>>,
    /// The connections with new output.
    schedule: RefCell<Schedule>,
    /// Tells the delivery that a connection was scheduled without a message in the inbox.
    has_replies: Notify,
    /// The tasks of the connections that wait until the node is no longer congested.
    held_back: RefCell<Vec<Waker>>,
    timers: RefCell<Timers>,
    /// Where the connections read into, one after the other.
    read_buffer: RefCell<Box<[u8]>>,
    json_ping: Rc<Frame>,
    protobuf_ping: Rc<Frame>,
}

/// The connections of a shard that are subscribed to one channel.
#[derive(Default)]
struct Subscribers {
    json: Slab<Rc<Connection>>,
    protobuf: Slab<Rc<Connection>>,
}

impl Subscribers {
    fn of(&mut self, encoding: Encoding) -> &mut Slab<Rc<Connection>> {
        match encoding {
            Encoding::Json => &mut self.json,
            Encoding::Protobuf => &mut self.protobuf,
        }
    }
}

/// Serves clients until `stop`, and then until all of them are gone. It fails if one of the tasks
/// does that every connection needs.
pub async fn run(
    node: Arc<Node>,
    index: ShardIndex,
    inbox: Inbox,
    listener: TcpListener,
    api: Api,
    stop: CancellationToken,
) -> io::Result<()> {
    let shard = Rc::new(Shard::new(node, index));
    // None of them ends by itself, and all of them end with the set.
    let mut tasks = JoinSet::new();
    tasks.spawn_local(Rc::clone(&shard).deliver(inbox));
    tasks.spawn_local(Rc::clone(&shard).run_timers());
    tasks.spawn_local(Rc::clone(&shard).release_clients());
    let serve = async {
        front_door::serve(&shard, listener, api, stop).await;
        shard.close_all().await;
    };
    select! {
        () = serve => Ok(()),
        Some(Err(error)) = tasks.join_next() => Err(io::Error::other(error)),
    }
}

impl Shard {
    fn new(node: Arc<Node>, index: ShardIndex) -> Self {
        let ping = |encoding| {
            let frame = Frame::reply(encoding, &Reply::default());
            Rc::new(frame.expect("a ping has no payload"))
        };
        Self {
            node,
            index,
            connections: RefCell::default(),
            channels: RefCell::default(),
            schedule: RefCell::default(),
            has_replies: Notify::new(),
            held_back: RefCell::default(),
            timers: RefCell::default(),
            read_buffer: RefCell::new(vec![0; READ_BYTES].into()),
            json_ping: ping(Encoding::Json),
            protobuf_ping: ping(Encoding::Protobuf),
        }
    }

    /// Gives a connection whose WebSocket handshake is done to its shard.
    fn place(self: &Rc<Self>, encoding: Encoding, stream: TcpStream) {
        let shard = self.node.place(self.index);
        if shard == self.index {
            return self.open(encoding, stream);
        }
        match stream.into_std() {
            Ok(stream) => self.node.hand_over(shard, stream, encoding),
            Err(error) => {
                warn!(%error, "cannot hand over a connection");
                self.node.remove_connection(shard);
            }
        }
    }

    fn open(self: &Rc<Self>, encoding: Encoding, stream: TcpStream) {
        let (reader, writer) = stream.into_split();
        let mut connections = self.connections.borrow_mut();
        let entry = connections.vacant_entry();
        let connection = Rc::new(Connection::new(encoding, entry.key(), writer));
        entry.insert(Rc::clone(&connection));
        drop(connections);
        self.set_timer(&connection, self.node.config.timeouts.connect);
        spawn_local(Rc::clone(self).serve(connection, reader));
    }

    async fn serve(self: Rc<Self>, connection: Rc<Connection>, mut reader: OwnedReadHalf) {
        let mut input = Input::default();
        while poll_fn(|context| connection.poll_open(context, &mut reader, &mut input, &self))
            .await
            .is_continue()
        {
            // Unlike a wake, this also lets the runtime look for sockets that have become ready.
            yield_now().await;
        }
        self.node.remove_connection(self.index);
        for subscription in connection.subscriptions.take() {
            self.remove_subscriber(connection.encoding, &subscription);
        }
        // Boxed, because every open connection would otherwise reserve the memory for it.
        let _ = Box::pin(timeout(LINGER, connection.finish(reader))).await;
        // Only now, because a shutdown waits for all connections.
        self.connections.borrow_mut().remove(connection.place);
    }

    /// Whether a client may not bring further commands now. Its task is then woken when it may.
    fn holds_back(&self, context: &Context<'_>) -> bool {
        let is_congested = self.node.is_congested();
        if is_congested {
            self.held_back.borrow_mut().push(context.waker().clone());
        }
        is_congested
    }

    async fn release_clients(self: Rc<Self>) {
        loop {
            self.node.relieved().await;
            self.held_back.take().into_iter().for_each(Waker::wake);
        }
    }

    /// Sends what waits for a client that has just sent something, now or a little later.
    fn flush_or_schedule(&self, connection: &Rc<Connection>) {
        let may_flush = self.schedule.borrow_mut().count_or_add(connection);
        if may_flush {
            connection.flush();
        } else {
            self.has_replies.notify_one();
        }
    }

    fn add_subscriber(&self, connection: &Rc<Connection>, channel: &str) -> Subscription {
        let mut channels = self.channels.borrow_mut();
        let name = match channels.get_key_value(channel) {
            Some((name, _)) => Arc::clone(name),
            None => self.node.join(channel, self.index),
        };
        let subscribers = channels.entry(Arc::clone(&name)).or_default();
        let same_encoding = subscribers.of(connection.encoding);
        Subscription {
            channel: name,
            place: same_encoding.insert(Rc::clone(connection)),
        }
    }

    fn remove_subscriber(&self, encoding: Encoding, subscription: &Subscription) {
        let mut channels = self.channels.borrow_mut();
        let Some(subscribers) = channels.get_mut(&subscription.channel) else {
            return;
        };
        subscribers.of(encoding).remove(subscription.place);
        if subscribers.json.is_empty() && subscribers.protobuf.is_empty() {
            channels.remove(&subscription.channel);
            self.node.leave(&subscription.channel, self.index);
        }
    }

    /// Passes the messages for this shard on to its connections.
    async fn deliver(self: Rc<Self>, mut inbox: Inbox) {
        let mut messages = Vec::with_capacity(INBOX_BATCH);
        loop {
            let next_write = self.schedule.borrow().wait();
            if next_write == Some(Duration::ZERO) || !inbox.is_empty() {
                // Clients that send get their turn first.
                yield_now().await;
                inbox.try_receive(&mut messages, INBOX_BATCH);
            } else if let Some(time) = next_write {
                let _ = timeout(time, inbox.receive(&mut messages, INBOX_BATCH)).await;
            } else {
                select! {
                    () = inbox.receive(&mut messages, INBOX_BATCH) => {}
                    () = self.has_replies.notified() => {}
                }
            }
            self.node.relieve();
            let now = self.schedule.borrow().now();
            for message in messages.drain(..) {
                match message {
                    ShardMessage::Broadcast(broadcast) => self.broadcast(&broadcast, now),
                    ShardMessage::Connection(stream, encoding) => self.take_over(stream, encoding),
                }
            }
            self.flush_scheduled(now);
        }
    }

    fn take_over(self: &Rc<Self>, stream: std::net::TcpStream, encoding: Encoding) {
        match TcpStream::from_std(stream) {
            Ok(stream) => self.open(encoding, stream),
            Err(error) => {
                warn!(%error, "cannot take over a connection");
                self.node.remove_connection(self.index);
            }
        }
    }

    fn broadcast(&self, broadcast: &Broadcast, now: Moment) {
        let channels = self.channels.borrow();
        let Some(subscribers) = channels.get(broadcast.channel()) else {
            return;
        };
        let mut schedule = self.schedule.borrow_mut();
        for (encoding, connections) in [
            (Encoding::Json, &subscribers.json),
            (Encoding::Protobuf, &subscribers.protobuf),
        ] {
            if connections.is_empty() {
                continue;
            }
            let Ok(frame) = broadcast.frame(encoding).map(Rc::new) else {
                for (_, connection) in connections {
                    connection.close(&Disconnect::INAPPROPRIATE_PROTOCOL);
                }
                continue;
            };
            for (_, connection) in connections {
                connection.queue(Rc::clone(&frame));
                if connection.can_flush() {
                    schedule.add(connection, now);
                }
            }
        }
    }

    fn flush_scheduled(&self, now: Moment) {
        let mut schedule = self.schedule.borrow_mut();
        for _ in 0..FLUSH_BATCH {
            let Some(connection) = schedule.next(now) else {
                break;
            };
            connection.flush();
        }
    }

    /// Replaces the timer of a connection.
    fn set_timer(&self, connection: &Connection, after: Duration) {
        let timer = self.timers.borrow_mut().set(connection.place, after);
        connection.due.set(timer.due);
    }

    async fn run_timers(self: Rc<Self>) {
        let mut ticks = interval(timers::TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let due = self.timers.borrow_mut().advance();
            for timer in due {
                let connection = self.connections.borrow().get(timer.place).cloned();
                if let Some(connection) = connection
                    && connection.due.get() == timer.due
                {
                    self.on_timer(&connection);
                }
            }
        }
    }

    fn on_timer(&self, connection: &Connection) {
        let timeouts = &self.node.config.timeouts;
        if connection.phase.get() == Phase::Connected {
            connection.phase.set(Phase::AwaitingPong);
            connection.ping(Rc::clone(match connection.encoding {
                Encoding::Json => &self.json_ping,
                Encoding::Protobuf => &self.protobuf_ping,
            }));
            return self.set_timer(connection, timeouts.pong);
        }
        let is_excused = connection.take_excuse();
        match connection.phase.get() {
            Phase::New if is_excused => self.set_timer(connection, timeouts.connect),
            Phase::New => connection.close(&Disconnect::STALE),
            Phase::AwaitingPong if !is_excused => connection.close(&Disconnect::NO_PONG),
            _ => {
                connection.phase.set(Phase::Connected);
                self.set_timer(connection, timeouts.ping_interval - timeouts.pong);
            }
        }
    }

    async fn close_all(&self) {
        while !self.connections.borrow().is_empty() {
            // Other shards may still hand over connections.
            for (_, connection) in &*self.connections.borrow() {
                connection.close(&Disconnect::SHUTDOWN);
            }
            sleep(timers::TICK).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        runtime::{Builder, LocalOptions},
    };

    use super::*;
    use crate::{
        config::{Namespaces, Timeouts},
        node::NodeConfig,
    };

    pub fn run_on_a_shard(test: impl Future<Output = ()>) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build_local(LocalOptions::default());
        runtime.unwrap().block_on(test);
    }

    fn shards(count: usize) -> (Vec<Rc<Shard>>, Vec<Inbox>) {
        let config = NodeConfig {
            namespaces: Namespaces::default(),
            allow_anonymous: true,
            timeouts: Timeouts {
                connect: Duration::from_secs(10),
                ping_interval: Duration::from_secs(25),
                pong: Duration::from_secs(8),
            },
        };
        let (node, inboxes) = Node::new(config, count);
        let node = Arc::new(node);
        let shards = (0..count as ShardIndex).map(|index| Shard::new(Arc::clone(&node), index));
        (shards.map(Rc::new).collect(), inboxes)
    }

    pub async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await;
        (client.unwrap(), listener.accept().await.unwrap().0)
    }

    /// Sends a command, and returns whether any reply comes soon.
    async fn gets_a_reply(client: &mut TcpStream, command: &str) -> bool {
        // The mask of zeros changes nothing.
        let mut frame = vec![0x81, 0x80 | command.len() as u8, 0, 0, 0, 0];
        frame.extend_from_slice(command.as_bytes());
        client.write_all(&frame).await.unwrap();
        has_output(client).await
    }

    async fn has_output(client: &mut TcpStream) -> bool {
        let mut output = [0; 1024];
        let read = timeout(Duration::from_millis(200), client.read(&mut output)).await;
        read.is_ok_and(|len| len.unwrap() > 0)
    }

    const CONNECT: &str = r#"{"id":1,"connect":{}}"#;

    #[test]
    fn a_congested_node_hears_its_clients_later_and_does_not_blame_them() {
        run_on_a_shard(async {
            let (shards, mut inboxes) = shards(1);
            let shard = &shards[0];
            spawn_local(Rc::clone(shard).release_clients());
            shard.node.join("news", 0);
            let data = Bytes::from(vec![b'1'; 5 * 1024 * 1024]);
            shard.node.publish("news", data, None);
            assert!(shard.node.is_congested());

            let (mut client, stream) = sockets().await;
            shard.place(Encoding::Json, stream);
            assert!(!gets_a_reply(&mut client, CONNECT).await);
            let connection = Rc::clone(&shard.connections.borrow()[0]);
            shard.on_timer(&connection);
            assert!(connection.can_flush(), "it has sent `connect` in time");

            spawn_local(Rc::clone(shard).deliver(inboxes.remove(0)));
            assert!(has_output(&mut client).await);
            assert_eq!(connection.phase.get(), Phase::Connected);
        });
    }

    /// It cannot have had anything to read yet, except answers to pings of its own.
    #[test]
    fn a_client_that_does_not_read_has_no_more_time_for_connect() {
        run_on_a_shard(async {
            let (shards, _inboxes) = shards(1);
            let (mut client, stream) = sockets().await;
            shards[0].place(Encoding::Json, stream);
            let ping = [&[0x89, 0xFD, 0, 0, 0, 0][..], &[b'x'; 125]].concat();
            let pings = ping.repeat(100);
            let send_forever = async {
                loop {
                    client.write_all(&pings).await.unwrap();
                }
            };
            let result = timeout(Duration::from_millis(200), send_forever).await;
            assert!(result.is_err());
            let connection = Rc::clone(&shards[0].connections.borrow()[0]);
            shards[0].on_timer(&connection);
            let mut output = Vec::new();
            let end = timeout(Duration::from_secs(4), client.read_to_end(&mut output)).await;
            assert!(end.is_ok(), "the connection is still open");
            assert!(output.ends_with(b"stale"));
        });
    }

    #[test]
    fn a_shard_with_more_connections_hands_new_ones_over() {
        run_on_a_shard(async {
            let (shards, inboxes) = shards(2);
            for (shard, inbox) in shards.iter().zip(inboxes) {
                spawn_local(Rc::clone(shard).deliver(inbox));
            }
            let mut clients = Vec::new();
            for _ in 0..40 {
                let (mut client, stream) = sockets().await;
                shards[0].place(Encoding::Json, stream);
                assert!(gets_a_reply(&mut client, CONNECT).await);
                clients.push(client);
            }
            let connections = |shard: &Shard| shard.connections.borrow().len();
            assert_eq!(connections(&shards[0]) + connections(&shards[1]), 40);
            assert!(connections(&shards[1]) > 10);
        });
    }
}
