use std::{
    cell::{Cell, RefCell},
    io,
    ops::ControlFlow,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll, Waker, ready},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, ReadBuf},
    net::tcp::{OwnedReadHalf, OwnedWriteHalf},
};
use uuid::Uuid;

use super::{Shard, output::Output, schedule::Pace};
use crate::{
    codes::Disconnect,
    frame::Frame,
    protocol::{Encoding, Reply},
    websocket::{self, OpCode},
};

/// What may wait for one client before it counts as too slow.
const MAX_WAITING_BYTES: usize = 1024 * 1024;

/// The largest message that a client may send.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// The most that is read from a client at once.
pub const READ_BYTES: usize = 64 * 1024;

/// The link to a client of this shard. While nothing happens it holds no buffers.
pub struct Connection {
    pub id: Uuid,
    /// The place among the connections of the shard.
    pub place: usize,
    pub encoding: Encoding,
    pub phase: Cell<Phase>,
    /// The tick at which the current timer is due. Timers with another one are void.
    pub due: Cell<u64>,
    pub subscriptions: RefCell<Vec<Subscription>>,
    /// Whether the shard will flush the output.
    pub is_scheduled: Cell<bool>,
    pub pace: Pace,
    writer: OwnedWriteHalf,
    output: RefCell<Output>,
    is_blocked: Cell<bool>,
    /// Whether nothing was read from the client for a while since the last deadline.
    was_unread: Cell<bool>,
    end: Cell<End>,
    waker: RefCell<Option<Waker>>,
}

pub struct Subscription {
    pub channel: Arc<str>,
    /// The place among the subscribers of the channel on this shard.
    pub place: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The client has not sent `connect`.
    New,
    /// The next timer sends a ping.
    Connected,
    /// The client has to answer a ping before the next timer.
    AwaitingPong,
    /// The client has answered the last ping, and the timer for that still runs.
    Answered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The connection is open.
    None,
    /// The last frames, with the reason, are on their way.
    Closing,
    /// The client is gone.
    Lost,
}

/// What a connection keeps between two reads. It is empty most of the time.
#[derive(Default)]
pub struct Input {
    /// The start of a frame.
    incomplete: Vec<u8>,
    /// The payload of the fragments so far, when a message has several.
    fragments: Option<Vec<u8>>,
}

impl Connection {
    pub fn new(encoding: Encoding, place: usize, writer: OwnedWriteHalf) -> Self {
        Self {
            id: Uuid::new_v4(),
            place,
            encoding,
            phase: Cell::new(Phase::New),
            due: Cell::default(),
            subscriptions: RefCell::default(),
            is_scheduled: Cell::new(false),
            pace: Pace::default(),
            writer,
            output: RefCell::default(),
            is_blocked: Cell::new(false),
            was_unread: Cell::new(false),
            end: Cell::new(End::None),
            waker: RefCell::default(),
        }
    }

    /// Queues a reply. It is sent with the next [`Self::flush`].
    pub fn reply(&self, reply: &Reply) {
        match Frame::reply(self.encoding, reply) {
            Ok(frame) => self.queue(Rc::new(frame)),
            Err(_) => self.close(&Disconnect::INAPPROPRIATE_PROTOCOL),
        }
    }

    /// Queues a frame. A client for which too much waits already, even after a write if one is
    /// possible, is too slow and is disconnected.
    pub fn queue(&self, frame: Rc<Frame>) {
        if self.end.get() != End::None {
            return;
        }
        if self.has_too_much() {
            self.flush();
            if self.has_too_much() {
                self.output.borrow_mut().drop_unsent();
                return self.close(&Disconnect::SLOW);
            }
        }
        self.output.borrow_mut().push(frame);
    }

    fn has_too_much(&self) -> bool {
        self.output.borrow().size() > MAX_WAITING_BYTES
    }

    /// Whether a flush could send something now.
    pub fn can_flush(&self) -> bool {
        self.end.get() == End::None && !self.is_blocked.get()
    }

    pub fn flush(&self) {
        if self.is_blocked.get() {
            return;
        }
        match self.output.borrow_mut().flush(&self.writer) {
            Ok(()) => return,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.is_blocked.set(true),
            Err(_) => self.end.set(End::Lost),
        }
        self.wake();
    }

    /// Sends a ping, however much waits already, and gives back the memory that earlier messages
    /// have needed.
    pub fn ping(&self, frame: Rc<Frame>) {
        if self.end.get() != End::None {
            return;
        }
        self.output.borrow_mut().push(frame);
        self.flush();
        self.output.borrow_mut().shrink();
    }

    /// Whether the client may have met its deadline without being heard, because nothing was read
    /// from it for a while. This is forgotten, so that a client that is gone misses the next one.
    pub fn take_excuse(&self) -> bool {
        self.was_unread.take()
    }

    /// Sends the reason after everything that already waits, and ends the connection.
    pub fn close(&self, disconnect: &Disconnect) {
        if self.end.get() != End::None {
            return;
        }
        let payload = websocket::close_payload(disconnect.code, disconnect.reason);
        let frame = Frame::control(OpCode::Close, &payload);
        self.output.borrow_mut().push(Rc::new(frame));
        self.end.set(End::Closing);
        self.wake();
    }

    fn wake(&self) {
        if let Some(waker) = &*self.waker.borrow() {
            waker.wake_by_ref();
        }
    }

    /// Handles what the client sends. It continues when others should get their turn first, and
    /// breaks when either side has ended the connection.
    pub fn poll_open(
        self: &Rc<Self>,
        context: &mut Context<'_>,
        reader: &mut OwnedReadHalf,
        input: &mut Input,
        shard: &Shard,
    ) -> Poll<ControlFlow<()>> {
        // The task of a connection never changes, and so neither does its waker.
        self.waker
            .borrow_mut()
            .get_or_insert_with(|| context.waker().clone());
        while self.end.get() == End::None {
            if self.is_blocked.get() {
                // Nothing is read from a client that does not read either. Its commands would
                // only cause more replies. Before `connect` there is nothing that it had to read.
                if self.phase.get() != Phase::New {
                    self.was_unread.set(true);
                }
                match ready!(self.writer.as_ref().poll_write_ready(context)) {
                    Ok(()) => {
                        self.is_blocked.set(false);
                        self.flush();
                    }
                    Err(_) => self.end.set(End::Lost),
                }
                continue;
            }
            if shard.holds_back(context) {
                self.was_unread.set(true);
                return Poll::Pending;
            }
            let mut buffer = shard.read_buffer.borrow_mut();
            let mut buffer = ReadBuf::new(&mut buffer);
            let read = ready!(Pin::new(&mut *reader).poll_read(context, &mut buffer));
            let data = buffer.filled_mut();
            if read.is_err() || data.is_empty() {
                self.end.set(End::Lost);
                break;
            }
            let is_busy = data.len() == READ_BYTES;
            self.read(data, input, shard);
            shard.flush_or_schedule(self);
            // Those that a congestion holds back are released in the order in which they came.
            if is_busy || shard.node.is_congested() {
                return Poll::Ready(ControlFlow::Continue(()));
            }
        }
        Poll::Ready(ControlFlow::Break(()))
    }

    fn read(self: &Rc<Self>, data: &mut [u8], input: &mut Input, shard: &Shard) {
        if input.incomplete.is_empty() {
            let used = self.read_frames(data, input, shard);
            input.incomplete.extend_from_slice(&data[used..]);
            return;
        }
        let mut buffer = std::mem::take(&mut input.incomplete);
        buffer.extend_from_slice(data);
        let used = self.read_frames(&mut buffer, input, shard);
        if used < buffer.len() {
            buffer.drain(..used);
            input.incomplete = buffer;
        }
    }

    /// Handles all complete frames, and returns how many bytes they take.
    fn read_frames(self: &Rc<Self>, data: &mut [u8], input: &mut Input, shard: &Shard) -> usize {
        let mut used = 0;
        while self.end.get() == End::None {
            match websocket::read(&mut data[used..], MAX_MESSAGE_BYTES) {
                Ok(Some(frame)) => {
                    let end = used + frame.payload.end;
                    let payload = &data[used..][frame.payload];
                    let result =
                        self.read_frame(frame.op_code, frame.is_final, payload, input, shard);
                    if let Err(disconnect) = result {
                        self.close(&disconnect);
                    }
                    used = end;
                }
                Ok(None) => return used,
                Err(disconnect) => self.close(&disconnect),
            }
        }
        data.len()
    }

    fn read_frame(
        self: &Rc<Self>,
        op_code: OpCode,
        is_final: bool,
        payload: &[u8],
        input: &mut Input,
        shard: &Shard,
    ) -> Result<(), Disconnect> {
        match (op_code, &mut input.fragments) {
            (OpCode::Text | OpCode::Binary, None) if is_final => shard.receive(self, payload),
            (OpCode::Text | OpCode::Binary, None) => {
                input.fragments = Some(payload.to_owned());
                Ok(())
            }
            (OpCode::Continuation, Some(fragments)) => {
                if fragments.len() + payload.len() > MAX_MESSAGE_BYTES {
                    return Err(Disconnect::TOO_LARGE);
                }
                fragments.extend_from_slice(payload);
                if !is_final {
                    return Ok(());
                }
                let message = input.fragments.take().unwrap_or_default();
                shard.receive(self, &message)
            }
            (OpCode::Ping, _) => {
                self.queue(Rc::new(Frame::control(OpCode::Pong, payload)));
                Ok(())
            }
            (OpCode::Pong, _) => Ok(()),
            (OpCode::Close, _) => Err(Disconnect::NORMAL),
            (OpCode::Text | OpCode::Binary, Some(_)) | (OpCode::Continuation, None) => {
                Err(Disconnect::PROTOCOL_ERROR)
            }
        }
    }

    /// Sends what is left and waits for the client to close its side. A connection that is closed
    /// while data from the client is unread would be reset, and the client could lose the reason.
    pub async fn finish(&self, mut reader: OwnedReadHalf) {
        while self.end.get() == End::Closing {
            let flushed = self.output.borrow_mut().flush(&self.writer);
            match flushed {
                Ok(()) => break,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && self.writer.writable().await.is_ok() => {}
                _ => return,
            }
        }
        if self.end.get() == End::Lost || self.shut_down().is_err() {
            return;
        }
        let mut discarded = [0; 512];
        while matches!(reader.read(&mut discarded).await, Ok(1..)) {}
    }

    fn shut_down(&self) -> io::Result<()> {
        socket2::SockRef::from(self.writer.as_ref()).shutdown(std::net::Shutdown::Write)
    }
}
