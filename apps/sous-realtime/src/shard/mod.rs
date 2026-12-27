//! A shard serves a part of the connections on a thread of its own. A connection stays on its
//! shard, so the state of both needs no locks.

mod commands;
mod connect;
mod connection;
mod feeds;
mod front_door;
mod output;
mod schedule;
mod strangers;
mod stream;
mod subscribe;
mod subscribers;
mod tasks;
mod timers;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    future::poll_fn,
    io,
    rc::Rc,
    sync::Arc,
    task::{Context, Waker},
    time::Duration,
};

use bytes::Bytes;
use slab::Slab;
use tokio::{
    net::{TcpListener, TcpStream, tcp::OwnedReadHalf},
    select,
    sync::{Barrier, Notify},
    task::{JoinSet, spawn_local, yield_now},
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::warn;

use crate::{
    api::Api,
    backend::ClientHeaders,
    codes::Disconnect,
    frame::{Frame, Wire},
    node::{Arrival, Broadcast, Inbox, Node, ShardIndex, ShardMessage, Stats},
    protocol::Reply,
};
use commands::Task;
use connection::{Connection, Input, Link, Phase, READ_BYTES};
use schedule::{Moment, Schedule};
pub use stream::SessionId;
use stream::Stream;
use subscribers::Channels;
use timers::{Purpose, Timers};

/// Time for a client to receive the reason of its disconnect and to close its side.
const LINGER: Duration = Duration::from_secs(5);

const MAX_EXPIRY_TIMER: Duration = Duration::from_mins(5);

/// Time between the slices of [`Shard::close_all`].
const CLOSE_INTERVAL: Duration = Duration::from_millis(50);

/// Time in which [`Shard::send_clients_away`] is done. All clients at once would come back at the same
/// moment.
const SEND_AWAY_TIME: Duration = Duration::from_secs(10);

/// Messages that are taken from the inbox at once.
const INBOX_BATCH: usize = 256;

/// Connections that are written to before others get their turn. Messages that arrive in between
/// join the output of the connections that still wait, and so share a write.
const FLUSH_BATCH: usize = 64;

/// How much more may wait for a client that receives in the body of a response. The HTTP server
/// only takes output when it has its turn, so a burst waits even for a client that reads.
const STREAM_PATIENCE: usize = 4;

pub struct Shard {
    node: Arc<Node>,
    index: ShardIndex,
    stats: Arc<Stats>,
    connections: RefCell<Slab<Rc<Connection>>>,
    /// The places of the connections of each user.
    users: RefCell<HashMap<Arc<str>, Vec<usize>>>,
    /// The places of the connections of which it is being found out who they are.
    entering: RefCell<HashSet<usize>>,
    channels: RefCell<Channels>,
    /// The users whose statuses clients of this shard watch, as if they were channels.
    watched: RefCell<Channels>,
    /// The connections with new output.
    schedule: RefCell<Schedule>,
    /// Tells the delivery that a connection was scheduled without a message in the inbox.
    has_replies: Notify,
    /// The tasks of the connections that wait until the node is no longer congested.
    held_back: RefCell<Vec<Waker>>,
    timers: RefCell<Timers>,
    /// Where the connections read into, one after the other.
    read_buffer: RefCell<Box<[u8]>>,
    /// For each [`Wire`].
    pings: [Rc<Frame>; Wire::ALL.len()],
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
    let answers = TaskTracker::new();
    // None of them ends by itself, and all of them end with the set.
    let mut tasks = JoinSet::new();
    tasks.spawn_local(Rc::clone(&shard).deliver(inbox));
    tasks.spawn_local(Rc::clone(&shard).run_timers());
    tasks.spawn_local(Rc::clone(&shard).release_clients());
    let serve = async {
        front_door::serve(&shard, listener, api, stop, &answers).await;
        shard.close_all().await;
        answers.close();
        answers.wait().await;
    };
    select! {
        () = serve => Ok(()),
        Some(Err(error)) = tasks.join_next() => Err(io::Error::other(error)),
    }
}

impl Shard {
    fn new(node: Arc<Node>, index: ShardIndex) -> Self {
        let ping = |wire| {
            let frame = Frame::reply(wire, &Reply::default());
            Rc::new(frame.expect("a ping has no payload"))
        };
        Self {
            stats: node.stats_of(index),
            node,
            index,
            connections: RefCell::default(),
            users: RefCell::default(),
            entering: RefCell::default(),
            channels: RefCell::default(),
            watched: RefCell::default(),
            schedule: RefCell::default(),
            has_replies: Notify::new(),
            held_back: RefCell::default(),
            timers: RefCell::default(),
            read_buffer: RefCell::new(vec![0; READ_BYTES].into()),
            pings: Wire::ALL.map(ping),
        }
    }

    /// Gives a client to the shard that is to serve it.
    fn place(self: &Rc<Self>, arrival: Arrival) {
        let shard = self.node.place(self.index);
        if shard == self.index {
            return self.open(arrival);
        }
        match arrival.stream.into_std() {
            Ok(stream) => {
                let arrival = Arrival {
                    stream,
                    wire: arrival.wire,
                    headers: arrival.headers,
                };
                self.node.hand_over(shard, arrival);
            }
            Err(error) => {
                warn!(%error, "cannot hand over a connection");
                self.node.remove_connection(shard);
            }
        }
    }

    fn open(self: &Rc<Self>, arrival: Arrival) {
        let (reader, writer) = arrival.stream.into_split();
        let link = Link::Socket(writer);
        self.open_link(link, arrival.wire, arrival.headers, Some(reader));
    }

    /// Opens a connection whose output goes into the body of a response. It stays on this shard.
    fn open_with_stream(
        self: &Rc<Self>,
        wire: Wire,
        headers: ClientHeaders,
        stream: Stream,
    ) -> Rc<Connection> {
        self.node.add_connection(self.index);
        let link = Link::Stream(Box::new(stream));
        self.open_link(link, wire, headers, None)
    }

    fn open_link(
        self: &Rc<Self>,
        link: Link,
        wire: Wire,
        headers: ClientHeaders,
        reader: Option<OwnedReadHalf>,
    ) -> Rc<Connection> {
        let mut max_waiting_bytes = self.node.config.limits.waiting_bytes.get();
        if matches!(link, Link::Stream(_)) {
            max_waiting_bytes = max_waiting_bytes.saturating_mul(STREAM_PATIENCE);
        }
        let mut connections = self.connections.borrow_mut();
        let entry = connections.vacant_entry();
        let connection = Rc::new(Connection::new(
            link,
            wire,
            headers,
            entry.key(),
            max_waiting_bytes,
            Arc::clone(&self.stats),
        ));
        entry.insert(Rc::clone(&connection));
        drop(connections);
        self.set_timer(&connection, self.node.config.timeouts.connect);
        spawn_local(Rc::clone(self).serve(Rc::clone(&connection), reader));
        connection
    }

    async fn serve(self: Rc<Self>, connection: Rc<Connection>, mut reader: Option<OwnedReadHalf>) {
        let mut input = Input::default();
        while poll_fn(|context| connection.poll_open(context, &mut reader, &mut input, &self))
            .await
            .is_continue()
        {
            // Unlike a wake, this also lets the runtime look for sockets that have become ready.
            yield_now().await;
        }
        // Nothing that it still waits for may change what is now taken apart.
        drop(input);
        self.forget_user(&connection);
        let subscriptions = connection.subscriptions.take();
        for subscription in &subscriptions {
            self.remove_subscriber(&connection, subscription);
        }
        // Boxed, because every open connection would otherwise reserve the memory for it.
        Box::pin(async {
            for subscription in subscriptions {
                self.leave(&connection, subscription).await;
            }
            let finished = timeout(LINGER, connection.finish(reader)).await;
            if finished.is_err() {
                connection.cut();
            }
        })
        .await;
        // Only now, because output may have waited until here, and a shutdown waits for everybody.
        self.connections.borrow_mut().remove(connection.place);
        self.node.remove_connection(self.index);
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
                    ShardMessage::Lost(channel, loss) => {
                        let outdated = self.channels.borrow_mut().lose(&channel, loss);
                        self.resynchronize(&channel, &outdated);
                    }
                    ShardMessage::Arrival(arrival) => self.take_over(*arrival),
                    ShardMessage::Request(session, message, answer) => {
                        let _ = answer.send(self.take_request(session, message));
                    }
                    ShardMessage::Control(control, _taken) => self.control(&control),
                    ShardMessage::SendClientsAway(barrier) => {
                        spawn_local(Rc::clone(&self).send_clients_away(barrier));
                    }
                    ShardMessage::ListChannels(pattern, answers) => {
                        for (channel, subscribers) in self.channels.borrow().iter() {
                            if pattern.fits(channel) {
                                let _ = answers.send((channel.to_owned(), subscribers));
                            }
                        }
                    }
                }
            }
            self.flush_scheduled(now);
        }
    }

    fn take_over(self: &Rc<Self>, arrival: Arrival<std::net::TcpStream>) {
        match TcpStream::from_std(arrival.stream) {
            Ok(stream) => self.open(Arrival {
                stream,
                wire: arrival.wire,
                headers: arrival.headers,
            }),
            Err(error) => {
                warn!(%error, "cannot take over a connection");
                self.node.remove_connection(self.index);
            }
        }
    }

    fn take_request(&self, session: SessionId, message: Bytes) -> bool {
        let connections = self.connections.borrow();
        let connection = connections.get(session.place);
        let max_bytes = self.node.config.limits.waiting_bytes.get();
        connection.is_some_and(|connection| connection.take_request(session, message, max_bytes))
    }

    fn broadcast(&self, broadcast: &Arc<Broadcast>, now: Moment) {
        let mut schedule = self.schedule.borrow_mut();
        let (channels, name) = match broadcast.user() {
            Some(user) => (&self.watched, user),
            None => (&self.channels, broadcast.channel()),
        };
        let mut channels = channels.borrow_mut();
        let outdated = channels.broadcast(name, broadcast, |connection| {
            if connection.can_flush() {
                schedule.add(connection, now);
            }
        });
        self.resynchronize(broadcast.channel(), &outdated);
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

    /// Replaces the timer of a connection for its pings and deadlines.
    fn set_timer(&self, connection: &Connection, after: Duration) {
        let mut timers = self.timers.borrow_mut();
        let due = timers.set(connection.place, Purpose::Liveness, after);
        connection.due.set(due);
    }

    /// Lets the connection be checked for what has expired, at the latest after this time. A check
    /// sets the next timer, so an earlier one is enough. Timers stay until they are due, even when
    /// they are void, so none is set far ahead.
    fn set_expiry_timer(&self, connection: &Connection, after: Duration) {
        let after = after.min(MAX_EXPIRY_TIMER);
        let mut timers = self.timers.borrow_mut();
        let current = connection.expiry_due.get();
        if current == 0 || timers.due(after) < current {
            let due = timers.set(connection.place, Purpose::Expiry, after);
            connection.expiry_due.set(due);
        }
    }

    async fn run_timers(self: Rc<Self>) {
        let mut ticks = interval(timers::TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let due = self.timers.borrow_mut().advance();
            for timer in due {
                let Some(connection) = self.connections.borrow().get(timer.place).cloned() else {
                    continue;
                };
                match timer.purpose {
                    Purpose::Liveness if connection.due.get() == timer.due => {
                        self.on_timer(&connection);
                    }
                    Purpose::Expiry if connection.expiry_due.get() == timer.due => {
                        connection.expiry_due.set(0);
                        connection.add_task(Task::CheckExpiry);
                    }
                    _ => {}
                }
            }
        }
    }

    fn on_timer(&self, connection: &Connection) {
        let timeouts = &self.node.config.timeouts;
        if connection.phase.get() == Phase::Connected {
            connection.phase.set(Phase::AwaitingPong);
            connection.ping(Rc::clone(&self.pings[connection.wire as usize]));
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

    /// Lets the clients connect again that are here now, some at a time. It begins when all shards are
    /// at the barrier.
    async fn send_clients_away(self: Rc<Self>, barrier: Arc<Barrier>) {
        let connections: Vec<_> = {
            let connections = self.connections.borrow();
            let connections = connections.iter();
            connections.map(|(_, one)| Rc::clone(one)).collect()
        };
        barrier.wait().await;
        let slices = (SEND_AWAY_TIME.as_millis() / CLOSE_INTERVAL.as_millis()) as usize;
        for some in connections.chunks(connections.len().div_ceil(slices).max(1)) {
            for connection in some {
                connection.close(&Disconnect::INSUFFICIENT_STATE);
            }
            sleep(CLOSE_INTERVAL).await;
        }
    }

    /// Closes the connections, some at a time, so that the clients do not all come to the other
    /// nodes at once. It takes half of the time that there is, and the rest is for slow clients.
    async fn close_all(&self) {
        let end = Instant::now() + self.node.config.timeouts.shutdown / 2;
        while !self.connections.borrow().is_empty() {
            let left = end.saturating_duration_since(Instant::now());
            let slices = left.as_millis().div_ceil(CLOSE_INTERVAL.as_millis()).max(1) as usize;
            // Other shards may still hand over connections, so this looks at all of them again.
            let mut open: Vec<_> = {
                let connections = self.connections.borrow();
                let connections = connections.iter().map(|(_, connection)| connection);
                connections
                    .filter(|connection| connection.is_open())
                    .cloned()
                    .collect()
            };
            // Clients without a socket of their own can no longer send, so they go first.
            open.sort_by_key(|connection| matches!(connection.link, Link::Socket(_)));
            for connection in open.iter().take(open.len().div_ceil(slices)) {
                connection.close(&Disconnect::SHUTDOWN);
            }
            sleep(CLOSE_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, num::NonZeroU32};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        runtime::{Builder, LocalOptions},
    };

    use super::*;
    use crate::{
        access::Grant,
        node::{Control, Order, PublishOptions, Target, testing},
    };

    pub fn run_on_a_shard(test: impl Future<Output = ()>) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build_local(LocalOptions::default());
        runtime.unwrap().block_on(test);
    }

    const NAMESPACES: &str = "[default]
        subscribe = \"everyone\"
        [default.activity.typing]
        lifetime = \"1m\"";

    fn shards(count: usize) -> (Vec<Rc<Shard>>, Vec<Inbox>) {
        let (mut node, inboxes) = testing::node(NAMESPACES, count);
        let limits = &mut Arc::get_mut(&mut node).unwrap().config.limits;
        limits.commands_per_second = NonZeroU32::MAX;
        let shards = (0..count as ShardIndex).map(|index| Shard::new(Arc::clone(&node), index));
        (shards.map(Rc::new).collect(), inboxes)
    }

    pub async fn sockets() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await;
        (client.unwrap(), listener.accept().await.unwrap().0)
    }

    fn arrival(stream: TcpStream) -> Arrival {
        Arrival {
            stream,
            wire: Wire::WebSocketJson,
            headers: ClientHeaders::default(),
        }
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

    /// Reads until this text arrives, and returns everything up to it.
    async fn read_until(client: &mut TcpStream, text: &str) -> String {
        let mut output = Vec::new();
        let read = async {
            loop {
                assert!(client.read_buf(&mut output).await.unwrap() > 0, "closed");
                let output = String::from_utf8_lossy(&output);
                if output.contains(text) {
                    return output.into_owned();
                }
            }
        };
        let output = timeout(Duration::from_secs(5), read).await;
        output.unwrap_or_else(|_| panic!("{text} does not come"))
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
            let message = testing::message(data);
            let node = &shard.node;
            let namespace = node.namespace("news").unwrap();
            let options = PublishOptions::default();
            let result = node.publish("news", namespace, Cow::Owned(message), &options);
            result.await.unwrap();
            assert!(shard.node.is_congested());

            let (mut client, stream) = sockets().await;
            shard.place(arrival(stream));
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
            shards[0].place(arrival(stream));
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

    /// Every subscription that expires asks for a check.
    #[test]
    fn checks_of_what_expires_do_not_pile_up() {
        run_on_a_shard(async {
            let (shards, _inboxes) = shards(1);
            let shard = &shards[0];
            let (_client, stream) = sockets().await;
            shard.place(arrival(stream));
            let connection = Rc::clone(&shard.connections.borrow()[0]);
            let count = |ticks: u32| {
                let mut timers = shard.timers.borrow_mut();
                let due = (0..ticks).flat_map(|_| timers.advance());
                due.filter(|timer| timer.purpose == Purpose::Expiry).count()
            };
            for _ in 0..100 {
                shard.set_expiry_timer(&connection, Duration::from_hours(24));
            }
            // An earlier one is needed as well.
            shard.set_expiry_timer(&connection, Duration::from_secs(2));
            assert_eq!(count(8), 1);
            assert_eq!(
                count(MAX_EXPIRY_TIMER.div_duration_f64(timers::TICK) as u32),
                1
            );
        });
    }

    #[test]
    fn a_client_that_leaves_is_not_counted_as_disconnected() {
        run_on_a_shard(async {
            let (shards, _inboxes) = shards(1);
            let (mut client, stream) = sockets().await;
            shards[0].place(arrival(stream));
            assert!(gets_a_reply(&mut client, CONNECT).await);
            client.write_all(&[0x88, 0x80, 0, 0, 0, 0]).await.unwrap();
            let mut end = Vec::new();
            client.read_to_end(&mut end).await.unwrap();
            assert_eq!(end[..4], [0x88, 2, 0x03, 0xE8]);
            assert!(shards[0].stats.disconnects.get().is_empty());
        });
    }

    #[test]
    fn nothing_is_left_of_somebody_whom_nobody_watches_any_more() {
        run_on_a_shard(async {
            let (shards, _inboxes) = shards(1);
            let shard = &shards[0];
            let mut clients = Vec::new();
            for ids in [r#""a","b""#, r#""b""#] {
                let (mut client, stream) = sockets().await;
                shard.place(arrival(stream));
                let watch = format!(
                    r#"{{"id":2,"subscribe":{{"channel":"status","data":{{"ids":[{ids}]}}}}}}"#
                );
                assert!(gets_a_reply(&mut client, CONNECT).await);
                assert!(gets_a_reply(&mut client, &watch).await);
                clients.push(client);
            }
            assert_eq!(shard.node.watched.len(), 2);
            let mut second = clients.pop().unwrap();
            drop(clients);
            let unsubscribe = r#"{"id":3,"unsubscribe":{"channel":"status"}}"#;
            // This is the last one for `b`, or becomes it a moment later.
            assert!(gets_a_reply(&mut second, unsubscribe).await);
            let is_over = async {
                while shard.node.watched.len() > 0 {
                    sleep(Duration::from_millis(1)).await;
                }
            };
            assert!(timeout(Duration::from_secs(5), is_over).await.is_ok());
        });
    }

    #[test]
    fn a_client_that_comes_back_at_once_is_not_sent_away_again() {
        run_on_a_shard(async {
            let (shards, _inboxes) = shards(2);
            let barrier = Arc::new(Barrier::new(2));
            let send_away = |shard: &Rc<Shard>| {
                let sent = Rc::clone(shard).send_clients_away(Arc::clone(&barrier));
                spawn_local(sent)
            };
            let (mut client, stream) = sockets().await;
            shards[0].place(arrival(stream));
            assert!(gets_a_reply(&mut client, CONNECT).await);
            send_away(&shards[0]);
            assert!(
                !has_output(&mut client).await,
                "the other shard is not ready"
            );
            send_away(&shards[1]);
            read_until(&mut client, "insufficient state").await;

            let (mut client, stream) = sockets().await;
            shards[1].place(arrival(stream));
            assert!(gets_a_reply(&mut client, CONNECT).await);
            assert!(!has_output(&mut client).await);
        });
    }

    /// Too much can happen in a feed before the client knows its state.
    #[test]
    fn a_client_begins_anew_in_feeds_that_the_server_has_chosen() {
        run_on_a_shard(async {
            let (shards, mut inboxes) = shards(1);
            let shard = &shards[0];
            spawn_local(Rc::clone(shard).deliver(inboxes.remove(0)));
            let node = Arc::clone(&shard.node);
            spawn_local(async move { node.run_feeds().await });
            let (mut client, stream) = sockets().await;
            shard.place(arrival(stream));
            assert!(gets_a_reply(&mut client, CONNECT).await);
            let connection = Rc::clone(&shard.connections.borrow()[0]);

            let states = [
                ("status", r#""data":{"robot":{"status":"offline"}}"#),
                ("activity:news", r#""data":{}"#),
            ];
            for (feed, state) in states {
                let grant = Grant {
                    ids: Some(vec!["robot".to_owned()]),
                    ..Grant::default()
                };
                let channel = feed.to_owned();
                let order = Order::Subscribe {
                    channel,
                    grant,
                    since: None,
                };
                let target = Target::default();
                shard.control(&Arc::new(Control { target, order }));
                read_until(&mut client, state).await;
                shard.resynchronize(feed, &[Rc::clone(&connection)]);
                let output = read_until(&mut client, state).await;
                assert!(output.contains(r#""unsubscribe":{"code":2500"#), "{output}");
                assert!(output.contains(r#""subscribe":{"#), "{output}");
            }

            let (robot, its_connection) = (Arc::from("robot"), testing::id(1));
            let entered = shard.node.enter_status(&robot, its_connection, None);
            entered.await.unwrap();
            read_until(&mut client, r#""robot":{"status":"ready""#).await;
            assert!(gets_a_reply(&mut client, r#"{"id":2,"subscribe":{"channel":"news"}}"#).await);
            let set = r#"{"id":3,"rpc":{"method":"activity:set","data":{"channel":"news","kind":"typing"}}}"#;
            assert!(gets_a_reply(&mut client, set).await);
            read_until(&mut client, r#""typing":"#).await;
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
                shards[0].place(arrival(stream));
                assert!(gets_a_reply(&mut client, CONNECT).await);
                clients.push(client);
            }
            let connections = |shard: &Shard| shard.connections.borrow().len();
            assert_eq!(connections(&shards[0]) + connections(&shards[1]), 40);
            assert!(connections(&shards[1]) > 10);
        });
    }
}
