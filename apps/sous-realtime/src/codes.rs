//! The error and disconnect codes of Centrifugo's client protocol.

use crate::protocol::ErrorReply;

/// Why a command failed. The connection stays open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientError {
    pub code: u32,
    pub message: &'static str,
}

impl ClientError {
    pub const UNKNOWN_CHANNEL: Self = Self::new(102, "unknown channel");
    pub const PERMISSION_DENIED: Self = Self::new(103, "permission denied");
    pub const METHOD_NOT_FOUND: Self = Self::new(104, "method not found");
    pub const ALREADY_SUBSCRIBED: Self = Self::new(105, "already subscribed");
    pub const LIMIT_EXCEEDED: Self = Self::new(106, "limit exceeded");
    pub const BAD_REQUEST: Self = Self::new(107, "bad request");
    pub const NOT_AVAILABLE: Self = Self::new(108, "not available");

    const fn new(code: u32, message: &'static str) -> Self {
        Self { code, message }
    }
}

impl From<ClientError> for ErrorReply {
    fn from(error: ClientError) -> Self {
        Self {
            code: error.code,
            message: error.message.to_owned(),
            temporary: false,
        }
    }
}

/// Why the server ends a connection. Clients reconnect after codes below 3500, except 1009, and
/// between 4000 and 4499.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disconnect {
    pub code: u16,
    pub reason: &'static str,
}

impl Disconnect {
    // The codes of WebSocket itself (RFC 6455, section 7.4.1).
    pub const NORMAL: Self = Self::new(1000, "");
    pub const PROTOCOL_ERROR: Self = Self::new(1002, "");
    pub const TOO_LARGE: Self = Self::new(1009, "");

    pub const SHUTDOWN: Self = Self::new(3001, "shutdown");
    pub const SLOW: Self = Self::new(3008, "slow");
    pub const NO_PONG: Self = Self::new(3012, "no pong");
    pub const BAD_REQUEST: Self = Self::new(3501, "bad request");
    pub const STALE: Self = Self::new(3502, "stale");
    pub const INAPPROPRIATE_PROTOCOL: Self = Self::new(3506, "inappropriate protocol");

    const fn new(code: u16, reason: &'static str) -> Self {
        Self { code, reason }
    }
}
