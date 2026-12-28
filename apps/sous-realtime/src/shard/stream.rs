//! The fallbacks for clients without WebSocket: HTTP streaming and Server-Sent Events. The server
//! sends in the body of a response that does not end, and the client in requests of their own.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fmt,
    pin::Pin,
    rc::Rc,
    str::FromStr,
    task::{Context, Poll, Waker},
};

use axum::body::Body;
use bytes::Bytes;
use futures_util::future::AbortHandle;
use hyper::body::{Body as HttpBody, Frame as HttpFrame};
use uuid::Uuid;

use super::connection::{Connection, Link};
use crate::{codes::Disconnect, node::ShardIndex};

/// The link to a client that receives in the body of a response.
pub struct Stream {
    /// Only the client knows it, so nobody else can send for it.
    secret: Uuid,
    /// The messages in requests that were not handled yet, and their size.
    requests: RefCell<VecDeque<Bytes>>,
    waiting_bytes: Cell<usize>,
    /// Waits for output.
    body: RefCell<Option<Waker>>,
    /// Whether the client has taken no output since the last ping.
    is_behind: Cell<bool>,
    /// Ends the task that serves the HTTP connection.
    http_task: AbortHandle,
}

/// What a client adds to its requests, so that they reach its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId {
    pub shard: ShardIndex,
    pub place: usize,
    secret: Uuid,
}

impl fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secret = self.secret.simple();
        write!(formatter, "{}-{}-{secret}", self.shard, self.place)
    }
}

impl FromStr for SessionId {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let mut parts = text.splitn(3, '-');
        let mut part = || parts.next().ok_or(());
        Ok(Self {
            shard: part()?.parse().map_err(|_| ())?,
            place: part()?.parse().map_err(|_| ())?,
            secret: part()?.parse().map_err(|_| ())?,
        })
    }
}

impl Stream {
    /// Starts with the message in the request that opened the stream.
    pub fn new(first_message: Bytes, http_task: AbortHandle) -> Self {
        Self {
            secret: Uuid::new_v4(),
            waiting_bytes: Cell::new(first_message.len()),
            requests: RefCell::new([first_message].into()),
            body: RefCell::default(),
            is_behind: Cell::new(false),
            http_task,
        }
    }

    /// Ends the HTTP connection. It would otherwise wait for a client that does not read, and keep
    /// all output for it.
    pub fn cut(&self) {
        self.http_task.abort();
    }

    pub fn session(&self, shard: ShardIndex, place: usize) -> SessionId {
        SessionId {
            shard,
            place,
            secret: self.secret,
        }
    }

    pub fn next_request(&self) -> Option<Bytes> {
        let message = self.requests.borrow_mut().pop_front()?;
        self.waiting_bytes.update(|bytes| bytes - message.len());
        Some(message)
    }

    pub fn wait_for_output(&self, context: &Context<'_>) {
        self.body.replace(Some(context.waker().clone()));
    }

    /// Whether the client has read nothing since the last ping. It can answer pings without reading
    /// them, because its answers come in requests of their own.
    pub fn is_behind(&self) -> bool {
        self.is_behind.get()
    }

    /// Counts the client as behind until it takes output, at least the ping that comes now.
    pub fn expect_reader(&self) {
        self.is_behind.set(true);
    }

    pub fn count_reader(&self) {
        self.is_behind.set(false);
    }

    pub fn wake_body(&self) {
        if let Some(waker) = self.body.take() {
            waker.wake();
        }
    }
}

impl Connection {
    /// The session of a client that sends with requests of their own.
    pub fn session_id(&self, shard: ShardIndex) -> Option<SessionId> {
        match &self.link {
            Link::Socket(_) => None,
            Link::Stream(stream) => Some(stream.session(shard, self.place)),
        }
    }

    /// Takes a message from a request with this session. Returns whether it is that of the
    /// connection.
    pub fn take_request(&self, session: SessionId, message: Bytes, max_bytes: usize) -> bool {
        let Link::Stream(stream) = &self.link else {
            return false;
        };
        if stream.secret != session.secret || !self.is_open() {
            return false;
        }
        let waiting = stream.waiting_bytes.get() + message.len();
        if waiting > max_bytes {
            self.close(&Disconnect::TOO_MANY_REQUESTS);
        } else {
            stream.waiting_bytes.set(waiting);
            stream.requests.borrow_mut().push_back(message);
            self.wake();
        }
        true
    }
}

/// The body of an answer: an ordinary one, or the output of a connection.
pub enum Answer {
    Ordinary(Body),
    Output(Rc<Connection>),
}

impl Default for Answer {
    fn default() -> Self {
        Self::Ordinary(Body::empty())
    }
}

impl From<Body> for Answer {
    fn from(body: Body) -> Self {
        Self::Ordinary(body)
    }
}

impl HttpBody for Answer {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<HttpFrame<Bytes>, axum::Error>>> {
        match &mut *self {
            Self::Ordinary(body) => Pin::new(body).poll_frame(context),
            Self::Output(connection) => {
                let frame = |bytes| Ok(HttpFrame::data(bytes));
                connection
                    .poll_output(context)
                    .map(|bytes| bytes.map(frame))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Ordinary(body) => body.is_end_stream(),
            Self::Output(_) => false,
        }
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        match self {
            Self::Ordinary(body) => body.size_hint(),
            Self::Output(_) => hyper::body::SizeHint::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_can_be_read_again() {
        let session = Stream::new(Bytes::new(), AbortHandle::new_pair().0).session(3, 70_000);
        assert_eq!(session.to_string().parse(), Ok(session));
        for text in [
            "",
            "3",
            "3-70000",
            "3-70000-",
            "3-70000-x",
            "-1-2-3",
            "a-b-c",
        ] {
            assert!(text.parse::<SessionId>().is_err(), "{text}");
        }
    }
}
