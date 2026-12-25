use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::VecDeque,
    future::poll_fn,
    io,
    ops::ControlFlow,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll, Waker, ready},
};

use bytes::Bytes;
use tokio::{
    io::{AsyncRead, AsyncReadExt, ReadBuf},
    net::tcp::{OwnedReadHalf, OwnedWriteHalf},
};
use uuid::Uuid;

use super::{
    Shard,
    commands::{Job, Task},
    output::Output,
    schedule::Pace,
    stream::Stream,
    subscribe::Subscription,
    subscribers::SubscriberKey,
    tasks::Renewer,
};
use crate::{
    backend::{Caller, ClientHeaders},
    codes::Disconnect,
    frame::{Frame, Wire},
    node::{Stats, User},
    protocol::{ClientInfo, Push, Reply},
    rate::Meter,
    websocket::{self, OpCode},
};

/// The most that is read from a client at once.
pub const READ_BYTES: usize = 64 * 1024;

/// The link to a client of this shard. While nothing happens it holds no buffers.
pub struct Connection {
    pub id: Uuid,
    /// The place among the connections of the shard.
    pub place: usize,
    pub wire: Wire,
    pub link: Link,
    pub phase: Cell<Phase>,
    /// The tick at which the current timer is due. Timers with another one are void.
    pub due: Cell<u64>,
    /// The same for the timer that ends or refreshes what has expired.
    pub expiry_due: Cell<u64>,
    pub identity: OnceCell<Box<Identity>>,
    pub subscriptions: RefCell<Vec<Subscription>>,
    pub commands: Meter,
    /// Those of the shard.
    pub stats: Arc<Stats>,
    /// Whether the shard will flush the output.
    pub is_scheduled: Cell<bool>,
    pub pace: Pace,
    /// What the backend will need of those with which the client came.
    pub headers: RefCell<ClientHeaders>,
    output: RefCell<Output>,
    /// What may wait for the client before it counts as too slow.
    max_waiting_bytes: usize,
    is_blocked: Cell<bool>,
    /// Whether nothing was read from the client for a while since the last deadline.
    was_unread: Cell<bool>,
    /// Whether the current job waits for somebody else, such as the backend.
    is_waiting: Cell<bool>,
    /// What the server does to the connection, after the current job.
    tasks: RefCell<VecDeque<Task>>,
    end: Cell<End>,
    waker: RefCell<Option<Waker>>,
}

/// How the server reaches the client.
pub enum Link {
    Socket(OwnedWriteHalf),
    /// The body of an HTTP response.
    Stream(Box<Stream>),
}

/// Who is behind a connection, once `connect` was accepted.
pub struct Identity {
    /// `None` for an anonymous connection.
    pub user: Option<Arc<User>>,
    pub info: RefCell<Bytes>,
    pub meta: RefCell<Bytes>,
    pub expire_at: Cell<Option<u64>>,
    pub renewer: Cell<Renewer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The client has not sent `connect`, or it was not accepted yet.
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
    /// What has to end before the client is heard again.
    job: Option<Job>,
    /// Whether something that was read already has to wait.
    is_paused: bool,
    /// The commands of the current message that have to wait.
    commands: Vec<u8>,
    /// The start of a frame. After a pause, complete frames can be in front of it.
    bytes: Vec<u8>,
    /// The payload of the fragments so far, when a message has several.
    fragments: Option<Vec<u8>>,
}

impl Connection {
    pub fn new(
        link: Link,
        wire: Wire,
        headers: ClientHeaders,
        place: usize,
        max_waiting_bytes: usize,
        stats: Arc<Stats>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            place,
            wire,
            link,
            phase: Cell::new(Phase::New),
            due: Cell::default(),
            expiry_due: Cell::default(),
            identity: OnceCell::new(),
            subscriptions: RefCell::default(),
            commands: Meter::default(),
            stats,
            is_scheduled: Cell::new(false),
            pace: Pace::default(),
            headers: RefCell::new(headers),
            output: RefCell::default(),
            max_waiting_bytes,
            is_blocked: Cell::new(false),
            was_unread: Cell::new(false),
            is_waiting: Cell::new(false),
            tasks: RefCell::default(),
            end: Cell::new(End::None),
            waker: RefCell::default(),
        }
    }

    pub fn user(&self) -> Option<&Arc<User>> {
        self.identity.get()?.user.as_ref()
    }

    /// The name of the user, which is empty for an anonymous connection.
    pub fn user_name(&self) -> &str {
        self.user().map_or("", |user| &user.name)
    }

    /// What the backend is told about the client.
    pub fn caller(&self) -> Caller<'_> {
        let meta = self.identity.get().map(|identity| identity.meta.borrow());
        Caller {
            client: self.id,
            user: self.user_name(),
            meta: meta.map_or_else(Bytes::new, |meta| meta.clone()),
            transport: self.wire.transport(),
            encoding: self.wire.encoding(),
            headers: self.headers.borrow().clone(),
        }
    }

    /// What others see of the client in every channel.
    pub fn conn_info(&self) -> Bytes {
        let info = self.identity.get().map(|identity| identity.info.borrow());
        info.map_or_else(Bytes::new, |info| info.clone())
    }

    /// What others see of the client. `channel_info` belongs to its subscription.
    pub fn info(&self, channel_info: Bytes) -> ClientInfo {
        ClientInfo {
            user: self.user_name().to_owned(),
            client: self.id.to_string(),
            conn_info: self.conn_info(),
            chan_info: channel_info,
        }
    }

    /// The key of this connection in a channel where it has this place.
    pub fn subscriber(&self, place: usize) -> SubscriberKey {
        let wire = self.wire;
        SubscriberKey { wire, place }
    }

    /// Queues a reply. It is sent with the next [`Self::flush`].
    pub fn reply(&self, reply: &Reply) {
        match Frame::reply(self.wire, reply) {
            Ok(frame) => self.queue(Rc::new(frame)),
            Err(_) => self.close(&Disconnect::INAPPROPRIATE_PROTOCOL),
        }
    }

    /// Like [`Self::reply`], for something that the client did not ask for.
    pub fn push(&self, push: Push) {
        self.reply(&push.into());
    }

    /// Queues a frame. A client for which too much waits already, even after a write if one is
    /// possible, is too slow and is disconnected. Replies do not count, because a client that does
    /// not read them cannot ask for more.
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
        self.stats.sent_messages.add(1);
        self.stats.sent_bytes.add(frame.as_bytes().len() as u64);
        self.output.borrow_mut().push(frame);
    }

    fn has_too_much(&self) -> bool {
        self.output.borrow().pushed_bytes() > self.max_waiting_bytes
    }

    /// Whether a flush could send something now.
    pub fn can_flush(&self) -> bool {
        self.end.get() == End::None && !self.is_blocked.get()
    }

    pub fn flush(&self) {
        if self.is_blocked.get() {
            return;
        }
        let writer = match &self.link {
            Link::Socket(writer) => writer,
            Link::Stream(stream) => return stream.wake_body(),
        };
        match self.output.borrow_mut().flush(writer) {
            Ok(()) => return,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.is_blocked.set(true),
            Err(_) => self.end.set(End::Lost),
        }
        self.wake();
    }

    /// Takes output for the body of a response. It is `None` after the last one.
    pub fn poll_output(&self, context: &Context<'_>) -> Poll<Option<Bytes>> {
        let mut output = self.output.borrow_mut();
        let had_many_replies = output.has_many_replies();
        if let Some(bytes) = output.take() {
            if had_many_replies {
                self.wake();
            }
            if let Link::Stream(stream) = &self.link {
                stream.count_reader();
            }
            return Poll::Ready(Some(bytes));
        }
        drop(output);
        if self.end.get() != End::None {
            return Poll::Ready(None);
        }
        if let Link::Stream(stream) = &self.link {
            stream.wait_for_output(context);
        }
        Poll::Pending
    }

    /// Sends a ping, however much waits already, and gives back the memory that earlier messages
    /// have needed.
    pub fn ping(&self, frame: Rc<Frame>) {
        if self.end.get() != End::None {
            return;
        }
        if let Link::Stream(stream) = &self.link {
            if stream.is_behind() {
                return self.close(&Disconnect::NO_PONG);
            }
            stream.expect_reader();
        }
        self.output.borrow_mut().push(frame);
        self.flush();
        self.output.borrow_mut().shrink();
    }

    /// Whether the client may have met its deadline without being heard, because nothing was read
    /// from it for a while. This is forgotten, so that a client that is gone misses the next one.
    pub fn take_excuse(&self) -> bool {
        self.was_unread.take() || self.is_waiting.get()
    }

    /// Lets the server do something to the connection, in turn with the commands of the client.
    pub fn add_task(&self, task: Task) {
        self.tasks.borrow_mut().push_back(task);
        self.wake();
    }

    /// Looks for something among the tasks that wait for their turn.
    pub fn find_task<R>(&self, find: impl Fn(&Task) -> Option<R>) -> Option<R> {
        self.tasks.borrow().iter().find_map(find)
    }

    /// Sends the reason after everything that already waits, and ends the connection.
    pub fn close(&self, disconnect: &Disconnect) {
        if self.end.get() != End::None {
            return;
        }
        // Otherwise it is the client that ends the connection.
        if *disconnect != Disconnect::NORMAL {
            self.stats.disconnects.add(disconnect.code);
        }
        let frame = Frame::disconnect(self.wire, disconnect);
        self.output.borrow_mut().push(Rc::new(frame));
        self.end.set(End::Closing);
        self.wake();
    }

    /// Ends the connection of a client that is gone.
    pub fn lose(&self) {
        self.end.set(End::Lost);
        self.wake();
    }

    pub fn is_open(&self) -> bool {
        self.end.get() == End::None
    }

    pub fn wake(&self) {
        if let Some(waker) = &*self.waker.borrow() {
            waker.wake_by_ref();
        }
    }

    /// Handles what the client sends, and what the server does to the connection. It continues when
    /// others should get their turn first, and breaks when either side has ended the connection.
    ///
    /// A client that sends with requests of their own has no `reader`.
    pub fn poll_open(
        self: &Rc<Self>,
        context: &mut Context<'_>,
        reader: &mut Option<OwnedReadHalf>,
        input: &mut Input,
        shard: &Rc<Shard>,
    ) -> Poll<ControlFlow<()>> {
        // The task of a connection never changes, and so neither does its waker.
        self.waker
            .borrow_mut()
            .get_or_insert_with(|| context.waker().clone());
        while self.is_open() {
            let is_blocked = self.poll_unblocked(context).is_pending();
            if input.job.is_none() {
                let task = self.tasks.borrow_mut().pop_front();
                input.job = task.map(|task| shard.perform(self, task));
            }
            if let Some(job) = &mut input.job {
                let result = job.as_mut().poll(context);
                self.is_waiting.set(result.is_pending());
                let result = ready!(result);
                input.job = None;
                self.finish_reading(result, shard);
                continue;
            }
            if is_blocked {
                // Nothing is read from a client that does not read either. Its commands would
                // only cause more replies. Before `connect` there is nothing that it had to read.
                if self.phase.get() != Phase::New {
                    self.was_unread.set(true);
                }
                return Poll::Pending;
            }
            if shard.holds_back(context) {
                self.was_unread.set(true);
                return Poll::Pending;
            }
            let mut is_busy = false;
            let was_paused = std::mem::take(&mut input.is_paused);
            let result = if was_paused {
                self.resume(input, shard, context)
            } else if let Some(reader) = reader {
                let mut buffer = shard.read_buffer.borrow_mut();
                let mut buffer = ReadBuf::new(&mut buffer);
                let read = ready!(Pin::new(reader).poll_read(context, &mut buffer));
                let data = buffer.filled_mut();
                if read.is_err() || data.is_empty() {
                    self.end.set(End::Lost);
                    break;
                }
                self.stats.received_bytes.add(data.len() as u64);
                is_busy = data.len() == READ_BYTES;
                self.read(data, input, shard, context)
            } else if let Some(message) = self.next_request() {
                self.stats.received_messages.add(1);
                self.stats.received_bytes.add(message.len() as u64);
                self.receive(&message, input, shard, context)
            } else {
                return Poll::Pending;
            };
            self.finish_reading(result, shard);
            // Those that a congestion holds back are released in the order in which they came.
            if is_busy || shard.node.is_congested() {
                return Poll::Ready(ControlFlow::Continue(()));
            }
        }
        Poll::Ready(ControlFlow::Break(()))
    }

    /// Writes more to a client that has read. It has to do that when many replies wait for it.
    fn poll_unblocked(&self, context: &mut Context<'_>) -> Poll<()> {
        if self.has_many_replies() {
            self.flush();
        }
        let Link::Socket(writer) = &self.link else {
            return if self.has_many_replies() {
                Poll::Pending
            } else {
                Poll::Ready(())
            };
        };
        while self.is_blocked.get() {
            if ready!(writer.as_ref().poll_write_ready(context)).is_err() {
                self.end.set(End::Lost);
                break;
            }
            self.is_blocked.set(false);
            self.flush();
        }
        Poll::Ready(())
    }

    fn has_many_replies(&self) -> bool {
        self.output.borrow().has_many_replies()
    }

    fn next_request(&self) -> Option<Bytes> {
        match &self.link {
            Link::Socket(_) => None,
            Link::Stream(stream) => stream.next_request(),
        }
    }

    fn finish_reading(self: &Rc<Self>, result: Result<(), Disconnect>, shard: &Shard) {
        if let Err(disconnect) = result {
            self.close(&disconnect);
        }
        shard.flush_or_schedule(self);
    }

    /// Goes on with what was already read, but had to wait.
    fn resume(
        self: &Rc<Self>,
        input: &mut Input,
        shard: &Rc<Shard>,
        context: &mut Context<'_>,
    ) -> Result<(), Disconnect> {
        let commands = std::mem::take(&mut input.commands);
        if !commands.is_empty() {
            self.receive(&commands, input, shard, context)?;
        }
        self.read(&mut [], input, shard, context)
    }

    fn read(
        self: &Rc<Self>,
        data: &mut [u8],
        input: &mut Input,
        shard: &Rc<Shard>,
        context: &mut Context<'_>,
    ) -> Result<(), Disconnect> {
        if input.bytes.is_empty() {
            let used = self.read_frames(data, input, shard, context)?;
            input.bytes.extend_from_slice(&data[used..]);
            return Ok(());
        }
        let mut bytes = std::mem::take(&mut input.bytes);
        bytes.extend_from_slice(data);
        let used = self.read_frames(&mut bytes, input, shard, context)?;
        if used < bytes.len() {
            bytes.drain(..used);
            input.bytes = bytes;
        }
        Ok(())
    }

    /// Handles complete frames until there is no other one or a job begins. Returns how many bytes
    /// they take.
    fn read_frames(
        self: &Rc<Self>,
        data: &mut [u8],
        input: &mut Input,
        shard: &Rc<Shard>,
        context: &mut Context<'_>,
    ) -> Result<usize, Disconnect> {
        let max_payload_len = shard.node.config.limits.message_bytes.get();
        let mut used = 0;
        while self.is_open()
            && !input.is_paused
            && let Some(frame) = websocket::read(&mut data[used..], max_payload_len)?
        {
            let payload = &data[used..][frame.payload.clone()];
            used += frame.payload.end;
            if frame.is_final && !frame.op_code.is_control() {
                self.stats.received_messages.add(1);
            }
            match (frame.op_code, &mut input.fragments) {
                (OpCode::Text | OpCode::Binary, None) if frame.is_final => {
                    self.receive(payload, input, shard, context)?;
                }
                (OpCode::Text | OpCode::Binary, None) => input.fragments = Some(payload.to_owned()),
                (OpCode::Continuation, Some(fragments)) => {
                    if fragments.len() + payload.len() > max_payload_len {
                        return Err(Disconnect::TOO_LARGE);
                    }
                    fragments.extend_from_slice(payload);
                    if frame.is_final {
                        let message = input.fragments.take().unwrap_or_default();
                        self.receive(&message, input, shard, context)?;
                    }
                }
                (OpCode::Ping, _) => {
                    shard.count_command(self)?;
                    self.queue(Rc::new(Frame::control(OpCode::Pong, payload)));
                }
                (OpCode::Pong, _) => {}
                (OpCode::Close, _) => return Err(Disconnect::NORMAL),
                (OpCode::Text | OpCode::Binary, Some(_)) | (OpCode::Continuation, None) => {
                    return Err(Disconnect::PROTOCOL_ERROR);
                }
            }
        }
        Ok(used)
    }

    /// Handles the commands in one message, one after the other. If one of them has to wait, it
    /// becomes the current job, and the others stay in `input`. They also do when the client first
    /// has to read.
    fn receive(
        self: &Rc<Self>,
        mut message: &[u8],
        input: &mut Input,
        shard: &Rc<Shard>,
        context: &mut Context<'_>,
    ) -> Result<(), Disconnect> {
        loop {
            let command = self.wire.encoding().take_command(&mut message);
            let command = command.map_err(|_| Disconnect::BAD_REQUEST)?;
            if let Some(mut job) = shard.handle(self, command)? {
                if let Poll::Ready(result) = job.as_mut().poll(context) {
                    result?;
                } else {
                    input.job = Some(job);
                }
            }
            if input.job.is_some() || self.has_many_replies() {
                input.commands.extend_from_slice(message);
                input.is_paused = true;
                return Ok(());
            }
            if message.is_empty() || !self.is_open() {
                return Ok(());
            }
        }
    }

    /// Ends a connection whose client takes too long for the last frames.
    pub fn cut(&self) {
        if let Link::Stream(stream) = &self.link {
            stream.cut();
        }
    }

    /// Sends what is left and waits for the client to close its side. A connection that is closed
    /// while data from the client is unread would be reset, and the client could lose the reason.
    pub async fn finish(&self, reader: Option<OwnedReadHalf>) {
        let (Link::Socket(writer), Some(mut reader)) = (&self.link, reader) else {
            self.flush();
            // The HTTP server ends its connection after the last frame.
            let poll_lost = |_: &mut Context<'_>| match self.end.get() {
                End::Lost => Poll::Ready(()),
                End::None | End::Closing => Poll::Pending,
            };
            return poll_fn(poll_lost).await;
        };
        while self.end.get() == End::Closing {
            let flushed = self.output.borrow_mut().flush(writer);
            match flushed {
                Ok(()) => break,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && writer.writable().await.is_ok() => {}
                _ => return,
            }
        }
        let socket = socket2::SockRef::from(writer.as_ref());
        if self.end.get() == End::Lost || socket.shutdown(std::net::Shutdown::Write).is_err() {
            return;
        }
        let mut discarded = [0; 512];
        while matches!(reader.read(&mut discarded).await, Ok(1..)) {}
    }
}
