//! The WebSocket connections, from the handshake to what the server sends.

use std::{io, net::Ipv4Addr, sync::atomic::Ordering, time::Duration};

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
    protocol::{Message, Reader, channel_name},
    statistics::{Received, Statistics},
};

/// Connections of all threads that are being opened at the same time. A listener of the server
/// has a queue of 4096.
const MOST_OPENING: u64 = 256;

/// How long a connection may take to open or to close.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(20);

/// The example of RFC 6455, whose answer is known.
const WEBSOCKET_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WEBSOCKET_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

const CONNECT_ID: u64 = 1;
const SUBSCRIBE_ID: u64 = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Opening,
    Handshake,
    Connect,
    Subscribe,
    Subscribed,
    Closing,
}

pub struct Connection {
    stream: TcpStream,
    stage: Stage,
    channel: u64,
    opened_at: u64,
    last_command: u64,
    /// The start of a frame whose rest has not arrived.
    input: Vec<u8>,
    /// Bytes for which the socket had no room.
    output: Vec<u8>,
    /// The payload of a message that comes in several frames.
    fragments: Vec<u8>,
    pub received: Received,
}

impl Worker {
    pub fn publish_as_subscriber(&mut self, sender: u64, stamp: Stamp) -> bool {
        let key = self.members[(sender / self.options.threads) as usize];
        // The server may have closed the connection.
        let Some(connection) = self.connections.get_mut(key) else {
            return false;
        };
        connection.last_command += 1;
        let channel = channel_name(connection.channel);
        let (encoding, payload_len) = (self.options.encoding, self.options.payload_len);
        let command = encoding.publish(connection.last_command, &channel, stamp, payload_len);
        connection.send_frame(encoding.op_code(), &command).is_ok()
    }

    pub fn open_connections(&mut self) {
        let plan = &self.options.plan;
        let threads = self.options.threads;
        let is_replacing = plan.replaced > 0;
        let (all, last) = if is_replacing {
            (plan.replaced, u64::MAX)
        } else {
            (MOST_OPENING, plan.connections)
        };
        let most_opening = all / threads + u64::from(self.thread < all % threads);
        while self.opening < most_opening && self.next_connection < last {
            let number = self.next_connection;
            self.next_connection += threads;
            match self.open_connection(number) {
                Ok(key) => {
                    self.opening += 1;
                    if !is_replacing {
                        self.members.push(key);
                    }
                }
                Err(error) => {
                    self.statistics
                        .note_problem(format!("cannot connect: {error}"));
                    self.shared.failed.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    fn open_connection(&mut self, number: u64) -> io::Result<usize> {
        let opened_at = self.shared.now();
        let address = self.options.address;
        let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.set_tcp_nodelay(true)?;
        if self.options.source_addresses > 1 {
            let offset = (number % u64::from(self.options.source_addresses)) as u32;
            let source = Ipv4Addr::from(u32::from(Ipv4Addr::LOCALHOST) + offset);
            socket.bind(&std::net::SocketAddr::from((source, 0)).into())?;
        }
        match socket.connect(&address.into()) {
            Err(error) if !is_in_progress(&error) => return Err(error),
            _ => {}
        }
        let mut stream = TcpStream::from_std(socket.into());
        let entry = self.connections.vacant_entry();
        let key = entry.key();
        let interest = Interest::READABLE | Interest::WRITABLE;
        self.poll
            .registry()
            .register(&mut stream, Token(key), interest)?;
        entry.insert(Connection {
            stream,
            stage: Stage::Opening,
            channel: number % self.options.plan.channels,
            opened_at,
            last_command: SUBSCRIBE_ID,
            input: Vec::new(),
            output: Vec::new(),
            fragments: Vec::new(),
            received: Received::default(),
        });
        Ok(key)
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
                let request = handshake_request(&self.options);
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
        Ok(position)
    }

    fn remove_connection(&mut self, key: usize, end: String) {
        let connection = self.connections.remove(key);
        let is_expected = connection.stage == Stage::Closing;
        if !is_expected {
            self.statistics.note_problem(end);
            if connection.stage != Stage::Subscribed {
                self.shared.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        if connection.stage != Stage::Subscribed {
            self.opening -= 1;
        }
    }

    pub fn close_stalled_connections(&mut self) {
        let now = self.shared.now();
        if self.opening == 0 || now - self.last_check < 1_000_000_000 {
            return;
        }
        self.last_check = now;
        let stalled = self.connections.iter().filter(|(_, connection)| {
            let age = Duration::from_nanos(now.saturating_sub(connection.opened_at));
            connection.stage != Stage::Subscribed && age > CONNECTION_TIMEOUT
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
        reader.read(frame, |message| {
            if let Message::Publication(stamp) = message {
                self.on_publication(connection, stamp);
            } else if result.is_ok() {
                result = self.on_other_message(connection, message);
            }
        });
        result
    }

    #[inline]
    fn on_publication(&mut self, connection: &mut Connection, stamp: Stamp) {
        let channels = self.options.plan.channels;
        if stamp.number % channels != connection.channel {
            self.statistics.misrouted += 1;
            return;
        }
        self.statistics.deliveries_in_window += u64::from(self.is_in_window);
        if !connection.received.insert(stamp.number / channels) {
            self.statistics.duplicated += 1;
        } else if self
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
            Message::Reply { id, error } => {
                if let Some(error) = error {
                    let command = match id {
                        CONNECT_ID => "connect",
                        SUBSCRIBE_ID => "subscribe",
                        _ => "publish",
                    };
                    let problem = format!("{command}: {error}");
                    if id > SUBSCRIBE_ID {
                        self.statistics.refused += 1;
                        self.statistics.note_problem(problem);
                        return Ok(());
                    }
                    return Err(problem);
                }
                match (id, connection.stage) {
                    (CONNECT_ID, Stage::Connect) => {
                        connection.stage = Stage::Subscribe;
                        let channel = channel_name(connection.channel);
                        let command = self.options.encoding.subscribe(SUBSCRIBE_ID, &channel);
                        self.send(connection, &command)
                    }
                    (SUBSCRIBE_ID, Stage::Subscribe) => self.on_subscribed(connection),
                    _ => Ok(()),
                }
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

    fn send(&self, connection: &mut Connection, command: &[u8]) -> Result<(), String> {
        let sent = connection.send_frame(self.options.encoding.op_code(), command);
        sent.map_err(|error| error.to_string())
    }
}

impl Connection {
    fn send_frame(&mut self, op_code: u8, payload: &[u8]) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(payload.len() + 14);
        frame::write(op_code, payload, &mut bytes);
        send(&mut self.stream, &mut self.output, &bytes)
    }
}

fn is_in_progress(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::INPROGRESS.raw_os_error())
}

fn handshake_request(options: &Options) -> String {
    let address = options.address;
    let subprotocol = options.encoding.subprotocol();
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
