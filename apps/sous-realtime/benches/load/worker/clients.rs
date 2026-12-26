//! The WebSocket connections, from the handshake to what the server sends.

use std::{
    collections::VecDeque,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::atomic::Ordering,
    time::Duration,
};

use mio::{Interest, Token, event::Event, net::TcpStream};
use socket2::{Domain, Socket, Type};

use super::{
    Shared, Timeline, Worker,
    socket::{Input, fill, flush, send},
};
use crate::{
    frame,
    options::Options,
    payload::Stamp,
    protocol::{Encoding, Message, Position, Reader, Subscription, channel_name},
    statistics::{Received, Statistics},
};

/// Connections of all threads that are being opened at the same time. A listener of the server
/// has a queue of 4096.
const MOST_OPENING: u64 = 256;

/// How long a connection may take to open or to close.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(20);

/// The same for a client that comes back after an outage. The official SDKs wait this long for an
/// answer by default.
const RETURN_TIMEOUT: Duration = Duration::from_secs(5);

/// The example of RFC 6455, whose answer is known.
const WEBSOCKET_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WEBSOCKET_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

const CONNECT_ID: u64 = 1;
const SUBSCRIBE_ID: u64 = 2;
const FOLLOW_ID: u64 = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Opening,
    Handshake,
    Connect,
    Subscribe,
    /// Subscribes to what others do in the channel.
    Follow,
    Subscribed,
    Closing,
}

/// What a client remembers when its connection ends.
#[derive(Default)]
pub struct Client {
    pub number: u64,
    pub channel: u64,
    /// How often it has tried to come back.
    pub attempts: u32,
    pub received: Received,
    position: Position,
}

pub struct Connection {
    stream: TcpStream,
    stage: Stage,
    pub client: Client,
    opened_at: u64,
    last_command: u64,
    /// When the changes of the subscription were due that have no answer yet, if they are measured.
    pub unanswered: VecDeque<Option<u64>>,
    /// The start of a frame whose rest has not arrived.
    input: Vec<u8>,
    /// Bytes for which the socket had no room.
    output: Vec<u8>,
    /// The payload of a message that comes in several frames.
    fragments: Vec<u8>,
}

impl Worker {
    /// Sends a command with an ID, about the channel of the client. Returns `None` if the server has
    /// closed the connection.
    pub fn command(
        &mut self,
        client: u64,
        encode: impl FnOnce(u64, Encoding, u64) -> Vec<u8>,
    ) -> Option<()> {
        let key = self.key_of(client);
        let connection = self.connections.get_mut(key)?;
        connection.last_command += 1;
        let encoding = self.options.encoding;
        let command = encode(connection.last_command, encoding, connection.client.channel);
        connection.send_frame(encoding.op_code(), &command).ok()
    }

    pub fn key_of(&self, client: u64) -> usize {
        self.members[(client / self.options.threads) as usize]
    }

    pub fn open_connections(&mut self) {
        let plan = &self.options.plan;
        let threads = self.options.threads;
        let is_replacing = plan.replaced > 0;
        let all = match plan.outage {
            _ if is_replacing => plan.replaced,
            Some(outage) if self.outage_end.is_some() => outage.in_progress,
            _ => MOST_OPENING,
        };
        let most_opening = all / threads + u64::from(self.thread < all % threads);
        while self.opening < most_opening {
            let client = if self.outage_end.is_some() {
                self.next_absent()
            } else {
                self.next_new_client()
            };
            let Some(client) = client else {
                return;
            };
            let opened_at = self.shared.now();
            match self.open_stream(&client) {
                Ok(stream) => {
                    self.opening += 1;
                    let connection = Connection::new(stream, client, opened_at);
                    let key = self.connections.insert(connection);
                    if !is_replacing {
                        self.members.push(key);
                    }
                }
                Err(error) => {
                    self.statistics
                        .note_problem(format!("cannot connect: {error}"));
                    self.give_up(client);
                    return;
                }
            }
        }
    }

    fn next_new_client(&mut self) -> Option<Client> {
        let plan = &self.options.plan;
        let number = self.next_connection;
        if plan.replaced == 0 && number >= plan.connections {
            return None;
        }
        self.next_connection += self.options.threads;
        Some(Client {
            number,
            channel: number % plan.channels,
            ..Client::default()
        })
    }

    /// The client could not connect or subscribe.
    fn give_up(&mut self, client: Client) {
        if self.outage_end.is_some() {
            self.retry_later(client);
        } else {
            self.shared.failed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Begins to connect. The connection must be the next one in the slab.
    fn open_stream(&self, client: &Client) -> io::Result<TcpStream> {
        let address = self.options.address_for(client.number, client.attempts);
        let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.set_tcp_nodelay(true)?;
        if self.options.source_addresses > 1 {
            let offset = (client.number % u64::from(self.options.source_addresses)) as u32;
            let source = Ipv4Addr::from(u32::from(Ipv4Addr::LOCALHOST) + offset);
            socket.bind(&SocketAddr::from((source, 0)).into())?;
        }
        match socket.connect(&address.into()) {
            Err(error) if !is_in_progress(&error) => return Err(error),
            _ => {}
        }
        let mut stream = TcpStream::from_std(socket.into());
        let token = Token(self.connections.vacant_key());
        let interest = Interest::READABLE | Interest::WRITABLE;
        self.poll
            .registry()
            .register(&mut stream, token, interest)?;
        Ok(stream)
    }

    pub fn on_event(&mut self, key: usize, event: &Event) {
        if let Err(end) = self.exchange(key, event) {
            self.remove_connection(key, end);
        }
    }

    /// Reads and writes what is possible. Returns why the connection has ended, if it has.
    fn exchange(&mut self, key: usize, event: &Event) -> Result<(), String> {
        let Some(connection) = self.connections.get_mut(key) else {
            return Ok(());
        };
        if event.is_writable() {
            if connection.stage == Stage::Opening {
                let error = connection.stream.take_error();
                if let Some(error) = error.map_err(|error| error.to_string())? {
                    return Err(format!("cannot connect: {error}"));
                }
                connection.stage = Stage::Handshake;
                let client = &connection.client;
                let address = self.options.address_for(client.number, client.attempts);
                let request = handshake_request(address, self.options.encoding);
                connection.output.extend(request.bytes());
            }
            let flushed = flush(&mut connection.stream, &mut connection.output);
            flushed.map_err(|error| error.to_string())?;
        }
        if !event.is_readable() {
            return Ok(());
        }
        loop {
            let connection = &mut self.connections[key];
            let input = &mut connection.input;
            let filled = match fill(&mut connection.stream, &mut self.buffer, input)? {
                Input::Bytes(filled) => filled,
                Input::Nothing => return Ok(()),
                Input::End => return Err("the server closed the connection".to_owned()),
            };
            let read_len = self.read_frames(key, filled)?;
            if read_len < filled {
                self.connections[key].input = self.buffer[read_len..filled].to_vec();
            }
            // The kernel had no more bytes, or it would have filled the buffer. But it does not
            // tell again that the server has closed the connection.
            if filled < self.buffer.len() && !event.is_read_closed() {
                return Ok(());
            }
        }
    }

    /// Handles all complete frames at the start of the buffer, and returns their length.
    fn read_frames(&mut self, key: usize, filled: usize) -> Result<usize, String> {
        let now = self.shared.now();
        let connection = &mut self.connections[key];
        let mut arrival = Arrival {
            now,
            options: &self.options,
            shared: &self.shared,
            timeline: self.timeline,
            outage_end: self.outage_end,
            is_in_window: self
                .timeline
                .is_some_and(|timeline| timeline.is_measured(now)),
            statistics: &mut self.statistics,
            opening: &mut self.opening,
        };
        let buffer = &self.buffer[..filled];
        let mut position = 0;
        if connection.stage == Stage::Handshake {
            let Some(len) = read_handshake(buffer)? else {
                return Ok(0);
            };
            position = len;
            connection.stage = Stage::Connect;
            let command = self.options.encoding.connect(CONNECT_ID);
            arrival.send(connection, &command)?;
        }
        while let Some((frame, len)) = frame::read(&buffer[position..])? {
            position += len;
            match frame.op_code {
                frame::TEXT | frame::BINARY if frame.is_final => {
                    arrival.read_messages(connection, &mut self.reader, frame.payload)?;
                }
                frame::TEXT | frame::BINARY | frame::CONTINUATION => {
                    connection.fragments.extend(frame.payload);
                    if frame.is_final {
                        let message = std::mem::take(&mut connection.fragments);
                        arrival.read_messages(connection, &mut self.reader, &message)?;
                    }
                }
                frame::PING => {
                    let sent = connection.send_frame(frame::PONG, frame.payload);
                    sent.map_err(|error| error.to_string())?;
                }
                frame::CLOSE if connection.stage != Stage::Closing => {
                    let code = frame.payload.first_chunk().copied().map(u16::from_be_bytes);
                    let reason =
                        String::from_utf8_lossy(frame.payload.get(2..).unwrap_or_default());
                    let code = code.unwrap_or_default();
                    return Err(format!("the server closed with {code} {reason}"));
                }
                // The server closes the connection after its own close frame.
                _ => {}
            }
        }
        if self
            .timeline
            .is_some_and(|timeline| timeline.is_measured(now))
        {
            self.statistics.received_bytes += position as u64;
        }
        Ok(position)
    }

    fn remove_connection(&mut self, key: usize, end: String) {
        let connection = self.connections.remove(key);
        if connection.stage != Stage::Subscribed {
            self.opening -= 1;
        }
        let is_expected = connection.stage == Stage::Closing;
        if !is_expected {
            self.statistics.note_problem(end);
            if connection.stage != Stage::Subscribed {
                self.give_up(connection.client);
            }
        }
    }

    pub fn close_stalled_connections(&mut self) {
        let now = self.shared.now();
        if self.opening == 0 || now - self.last_check < 1_000_000_000 {
            return;
        }
        self.last_check = now;
        let timeout = if self.outage_end.is_some() {
            RETURN_TIMEOUT
        } else {
            CONNECTION_TIMEOUT
        };
        let stalled = self.connections.iter().filter(|(_, connection)| {
            let age = Duration::from_nanos(now.saturating_sub(connection.opened_at));
            connection.stage != Stage::Subscribed && age > timeout
        });
        for key in stalled.map(|(key, _)| key).collect::<Vec<_>>() {
            let stage = std::mem::replace(&mut self.connections[key].stage, Stage::Opening);
            self.remove_connection(key, format!("no progress in the stage {stage:?}"));
        }
    }
}

/// What the handling of received bytes needs of the worker besides the connection.
struct Arrival<'a> {
    now: u64,
    options: &'a Options,
    shared: &'a Shared,
    timeline: Option<Timeline>,
    outage_end: Option<u64>,
    is_in_window: bool,
    statistics: &'a mut Statistics,
    opening: &'a mut u64,
}

impl Arrival<'_> {
    fn read_messages(
        &mut self,
        connection: &mut Connection,
        reader: &mut Reader,
        frame: &[u8],
    ) -> Result<(), String> {
        let mut result = Ok(());
        let (is_in_window, mut pings) = (self.is_in_window, 0);
        let messages = reader.read(frame, |message| match message {
            Message::Publication(stamp) => self.on_publication(connection, stamp),
            _ => {
                pings += u64::from(message == Message::Ping);
                if result.is_ok() {
                    result = self.on_other_message(connection, message);
                }
            }
        });
        if is_in_window {
            self.statistics.received_messages += messages - pings;
        }
        result
    }

    #[inline]
    fn on_publication(&mut self, connection: &mut Connection, stamp: Stamp) {
        let channels = self.options.plan.channels;
        let client = &mut connection.client;
        if stamp.number % channels != client.channel {
            self.statistics.misrouted += 1;
            return;
        }
        self.statistics.deliveries_in_window += u64::from(self.is_in_window);
        if !client.received.insert(stamp.number / channels) {
            // An activity goes on, which receivers may hear any number of times.
            let is_repeated = self.options.plan.activity().is_none();
            self.statistics.duplicated += u64::from(is_repeated);
            return;
        }
        // Offsets have no gaps, so a client that counts does not have to read them.
        client.position.offset += 1;
        if self
            .timeline
            .is_some_and(|timeline| timeline.is_measured(stamp.due_at))
        {
            self.statistics.measured_delivered += 1;
            let latency = self.now.saturating_sub(stamp.due_at);
            self.statistics.delivery_latency.record(latency);
        }
    }

    fn on_other_message(
        &mut self,
        connection: &mut Connection,
        message: Message,
    ) -> Result<(), String> {
        match message {
            Message::Ping => {
                self.statistics.pings_in_window += u64::from(self.is_in_window);
                self.send(connection, self.options.encoding.pong())
            }
            Message::Reply {
                id,
                error,
                subscription,
            } => {
                let due_at = if id > FOLLOW_ID {
                    connection.unanswered.pop_front().flatten()
                } else {
                    None
                };
                if let Some(error) = error {
                    let command = match id {
                        CONNECT_ID => "connect",
                        SUBSCRIBE_ID | FOLLOW_ID => "subscribe",
                        _ => "action",
                    };
                    let problem = format!("{command}: {error}");
                    if id > FOLLOW_ID {
                        self.statistics.refused += 1;
                        self.statistics.note_problem(problem);
                        return Ok(());
                    }
                    return Err(problem);
                }
                match (id, connection.stage) {
                    (CONNECT_ID, Stage::Connect) => {
                        connection.stage = Stage::Subscribe;
                        let client = &connection.client;
                        let since = self.outage_end.map(|_| &client.position);
                        let channel = channel_name(client.channel);
                        let encoding = self.options.encoding;
                        let command = encoding.subscribe(SUBSCRIBE_ID, &channel, since);
                        self.send(connection, &command)
                    }
                    (SUBSCRIBE_ID, Stage::Subscribe) => {
                        let subscription = subscription.ok_or("a reply has no subscription")?;
                        if let Some(outage_end) = self.outage_end {
                            self.on_returned(connection, outage_end, &subscription);
                            return Ok(());
                        }
                        connection.client.position = subscription.position;
                        let Some(style) = self.options.plan.activity() else {
                            return self.on_subscribed(connection);
                        };
                        connection.stage = Stage::Follow;
                        let feed = style.feed_name(connection.client.channel);
                        let command = self.options.encoding.subscribe(FOLLOW_ID, &feed, None);
                        self.send(connection, &command)
                    }
                    (FOLLOW_ID, Stage::Follow) => self.on_subscribed(connection),
                    _ => {
                        if let Some(due_at) = due_at {
                            self.statistics.measured_delivered += 1;
                            let latency = self.now.saturating_sub(due_at);
                            self.statistics.delivery_latency.record(latency);
                        }
                        Ok(())
                    }
                }
            }
            Message::Ended(clients) => {
                self.statistics.measured_delivered += clients;
                Ok(())
            }
            Message::Unexpected(message) => {
                self.statistics
                    .note_problem(format!("unexpected message: {message}"));
                Ok(())
            }
            Message::Publication(_) => Ok(()),
        }
    }

    fn on_subscribed(&mut self, connection: &mut Connection) -> Result<(), String> {
        self.shared.subscribed.fetch_add(1, Ordering::Relaxed);
        let latency = self.now - connection.opened_at;
        if self.options.plan.replaced == 0 {
            connection.stage = Stage::Subscribed;
            *self.opening -= 1;
            self.statistics.connect_latency.record(latency);
            return Ok(());
        }
        if self.is_in_window {
            self.statistics.connects_in_window += 1;
            self.statistics.connect_latency.record(latency);
        }
        connection.stage = Stage::Closing;
        let normal_closure = 1000_u16.to_be_bytes();
        let sent = connection.send_frame(frame::CLOSE, &normal_closure);
        sent.map_err(|error| error.to_string())
    }

    /// The missed publications are in the same reply.
    fn on_returned(
        &mut self,
        connection: &mut Connection,
        outage_end: u64,
        subscription: &Subscription,
    ) {
        connection.stage = Stage::Subscribed;
        *self.opening -= 1;
        if subscription.is_recovered {
            let latencies = &mut self.statistics.recovery_latency;
            latencies.record(self.now - outage_end);
        } else {
            self.statistics.not_recovered += 1;
        }
        self.shared.subscribed.fetch_add(1, Ordering::Relaxed);
    }

    fn send(&self, connection: &mut Connection, command: &[u8]) -> Result<(), String> {
        let sent = connection.send_frame(self.options.encoding.op_code(), command);
        sent.map_err(|error| error.to_string())
    }
}

impl Connection {
    fn new(stream: TcpStream, client: Client, opened_at: u64) -> Self {
        Self {
            stream,
            stage: Stage::Opening,
            client,
            opened_at,
            last_command: FOLLOW_ID,
            unanswered: VecDeque::new(),
            input: Vec::new(),
            output: Vec::new(),
            fragments: Vec::new(),
        }
    }

    fn send_frame(&mut self, op_code: u8, payload: &[u8]) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(payload.len() + 14);
        frame::write(op_code, payload, &mut bytes);
        send(&mut self.stream, &mut self.output, &bytes)
    }
}

fn is_in_progress(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::INPROGRESS.raw_os_error())
}

fn handshake_request(address: SocketAddr, encoding: Encoding) -> String {
    let subprotocol = encoding.subprotocol();
    let subprotocol = subprotocol.map(|name| format!("Sec-WebSocket-Protocol: {name}\r\n"));
    let subprotocol = subprotocol.unwrap_or_default();
    format!(
        "GET /connection/websocket HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {WEBSOCKET_KEY}\r\n{subprotocol}\r\n"
    )
}

/// Checks the answer to the handshake, and returns its length once it is complete.
fn read_handshake(buffer: &[u8]) -> Result<Option<usize>, String> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut head = httparse::Response::new(&mut headers);
    let len = match head.parse(buffer).map_err(|error| error.to_string())? {
        httparse::Status::Complete(len) => len,
        httparse::Status::Partial => return Ok(None),
    };
    let is_accepted = head.code == Some(101)
        && head.headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case("sec-websocket-accept")
                && header.value == WEBSOCKET_ACCEPT.as_bytes()
        });
    if !is_accepted {
        let status = head.code.unwrap_or_default();
        return Err(format!("the server refused the handshake with {status}"));
    }
    Ok(Some(len))
}
