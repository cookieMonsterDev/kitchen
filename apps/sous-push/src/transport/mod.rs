//! Connections to providers. This module knows HTTP, and nothing of Apple or Google.
//!
//! Connections ask the dispatcher for [`Work`] when they have room, so a slow one holds nothing back,
//! and urgent messages never wait behind others that were already given out.

mod addresses;
mod connection;
mod connector;
mod h2;
mod http1;
mod pool;
#[cfg(test)]
mod testing;
mod tls;

use std::{
    fmt::{self, Debug, Formatter},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

use bytes::Bytes;
use http::{
    HeaderMap, StatusCode,
    uri::{Authority, PathAndQuery},
};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{
    providers::{TargetKey, has_fixed_host, is_known_service},
    reason::Refusal,
};

pub use addresses::{AddressPolicy, BadEndpoint, Blocked};
pub use connector::{Connector, SystemDns};
pub use pool::connect;
pub use tls::TlsConfig;

/// More of an answer is not read.
pub const MAX_ANSWER_BYTES: usize = 4096;

/// What the connections of one target work on. The dispatcher implements it.
pub trait Work: Send + Sync + 'static {
    /// One delivery.
    type Job: Send + 'static;

    /// Moves up to `free` jobs into `jobs`, urgent ones first. Others may use at most
    /// `free - reserve`. It never waits.
    fn take(&self, free: usize, reserve: usize, jobs: &mut Vec<Self::Job>);

    /// Resolves when [`Self::take`] would give something, at once when that is already so. With
    /// `only_urgent`, that is an urgent job. Several connections can wait at the same time.
    fn wanted(&self, only_urgent: bool) -> impl Future<Output = ()> + Send;

    /// The request of a job, asked just before it is sent. A refused one comes back through
    /// [`Self::done`] like the others.
    fn request(&self, job: &mut Self::Job) -> Result<PushRequest, Refusal>;

    /// Takes the results of one turn. `jobs` is empty afterwards.
    fn done(&self, jobs: &mut Vec<(Self::Job, Result<Answer, SendError>)>);

    /// No connection could be opened, and the next attempt is at `retry_at`. Nothing is taken until
    /// then, unless another connection is open.
    fn unreachable(&self, error: SendError, retry_at: Instant);

    /// A connection ended. The reason is one of a few words.
    fn closed(&self, reason: &'static str);
}

/// A `POST` to a target. Its path has the address of a device, and its body the content.
pub struct PushRequest {
    pub path: PathAndQuery,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// The text of a provider can quote the address of a device.
pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    /// At most [`MAX_ANSWER_BYTES`].
    pub body: Bytes,
}

impl Debug for PushRequest {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "PushRequest({} bytes, hidden)", self.body.len())
    }
}

impl Debug for Answer {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let (status, bytes) = (self.status.as_u16(), self.body.len());
        write!(formatter, "Answer({status}, {bytes} bytes, hidden)")
    }
}

/// Why a request has no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// It was not sent, because [`Work::request`] refused it.
    Refused(Refusal),
    /// The provider certainly did not look at it.
    NotProcessed,
    /// It was sent, so the provider may have taken it.
    NoAnswer,
    /// DNS, TCP or TLS failed. The text is for the log.
    Unreachable(&'static str),
    /// The host has an address that is not allowed.
    Blocked,
}

/// One provider with one set of credentials and one host.
#[derive(Clone, Debug)]
pub struct Target {
    pub key: TargetKey,
    pub authority: Authority,
    pub alpn: Alpn,
    /// Whether a device named the host. Then its addresses are checked.
    pub is_from_device: bool,
    /// Whether the operator listed this origin in `[<app>.unified_push].known_servers`, so it is
    /// not held to the 16-place stranger limit while still enforcing `is_from_device` SSRF checks.
    pub is_known_server: bool,
    pub limits: ConnectionLimits,
}

impl Target {
    /// Whether a device named the host, and it is none of the large push services or an
    /// operator-configured known server. It gets less, so that nobody can tie up the server with a
    /// slow one.
    pub fn is_stranger(&self) -> bool {
        self.is_from_device && !self.is_known_server && !is_known_service(&self.key.scope)
    }

    /// Whether a device can name any number of hosts like this one, so that their number needs a limit.
    pub fn is_one_of_many(&self) -> bool {
        self.is_from_device && !self.is_known_server && !has_fixed_host(&self.key.scope)
    }
}

/// What a connection may speak. It always has TLS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alpn {
    H2,
    H2OrHttp1,
    Http1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionLimits {
    pub max_connections: usize,
    /// Apple allows one stream until it has accepted a token on the connection.
    pub starts_with_one: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnectionState {
    pub connections: usize,
    pub in_flight: usize,
}

/// The connections of a target, seen from the dispatcher.
#[derive(Clone, Default)]
pub struct TargetHandle(Arc<Shared>);

#[derive(Default)]
struct Shared {
    connections: AtomicUsize,
    in_flight: AtomicUsize,
    reopen: Notify,
    closed: CancellationToken,
}

impl TargetHandle {
    pub fn state(&self) -> ConnectionState {
        ConnectionState {
            connections: self.0.connections.load(Relaxed),
            in_flight: self.0.in_flight.load(Relaxed),
        }
    }

    /// Updates connection and in-flight counts for targets managed outside HTTP pools (direct
    /// WebSockets).
    pub fn set_state(&self, connections: usize, in_flight: usize) {
        self.0.connections.store(connections, Relaxed);
        self.0.in_flight.store(in_flight, Relaxed);
    }

    /// Replaces all connections, because the provider refused the credentials on them.
    pub fn reopen(&self) {
        self.0.reopen.notify_one();
    }

    /// Ends the connections of a target that is not used any more, once nothing is in flight.
    pub fn close(&self) {
        self.0.closed.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_shows_nothing_of_a_request_and_its_answer() {
        let headers = HeaderMap::from_iter([(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_static("hunter2"),
        )]);
        let request = PushRequest {
            path: "/3/device/hunter2".parse().unwrap(),
            headers: headers.clone(),
            body: "hunter2".into(),
        };
        assert_eq!(format!("{request:?}"), "PushRequest(7 bytes, hidden)");
        let answer = Answer {
            status: StatusCode::BAD_REQUEST,
            headers,
            body: "hunter2 is not a token".into(),
        };
        assert_eq!(format!("{answer:?}"), "Answer(400, 22 bytes, hidden)");
    }
}
