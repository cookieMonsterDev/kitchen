//! The codes of the client protocol and the server API, with which a server explains what it did.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::protocol::ErrorReply;

/// Defines the codes that the server itself uses, together with the list of them.
macro_rules! own_codes {
    ($type:ident { $($name:ident = $value:expr;)* }) => {
        impl $type {
            $(pub const $name: Self = $value;)*

            const OWN: &[Self] = &[$(Self::$name),*];
        }
    };
}

/// Why a command or a request to the server API failed. The connection stays open.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "ErrorFields")]
pub struct ClientError {
    pub code: u32,
    /// The backend can choose its own.
    pub message: Cow<'static, str>,
    /// Whether the same command may work later.
    pub is_temporary: bool,
}

own_codes! {
    ClientError {
        INTERNAL = Self::temporary(100, "internal server error");
        UNKNOWN_CHANNEL = Self::new(102, "unknown channel");
        PERMISSION_DENIED = Self::new(103, "permission denied");
        METHOD_NOT_FOUND = Self::new(104, "not found");
        ALREADY_SUBSCRIBED = Self::new(105, "already subscribed");
        LIMIT_EXCEEDED = Self::new(106, "limit exceeded");
        BAD_REQUEST = Self::new(107, "bad request");
        NOT_AVAILABLE = Self::new(108, "not available");
        TOKEN_EXPIRED = Self::new(109, "token expired");
        EXPIRED = Self::new(110, "expired");
        TOO_MANY_REQUESTS = Self::temporary(111, "too many requests");
        UNRECOVERABLE_POSITION = Self::new(112, "unrecoverable position");
    }
}

impl ClientError {
    const fn new(code: u32, message: &'static str) -> Self {
        Self {
            code,
            message: Cow::Borrowed(message),
            is_temporary: false,
        }
    }

    const fn temporary(code: u32, message: &'static str) -> Self {
        Self {
            code,
            message: Cow::Borrowed(message),
            is_temporary: true,
        }
    }
}

impl From<ClientError> for ErrorReply {
    fn from(error: ClientError) -> Self {
        Self {
            code: error.code,
            message: error.message.into_owned(),
            temporary: error.is_temporary,
        }
    }
}

/// Why the server ends a connection. Clients reconnect after codes below 3500, except 1009, and
/// between 4000 and 4499.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DisconnectFields")]
pub struct Disconnect {
    pub code: u16,
    /// The backend can choose its own.
    pub reason: Cow<'static, str>,
}

own_codes! {
    Disconnect {
        // Two codes of WebSocket itself (RFC 6455, section 7.4.1).
        PROTOCOL_ERROR = Self::new(1002, "");
        TOO_LARGE = Self::new(1009, "");

        SHUTDOWN = Self::new(3001, "shutdown");
        EXPIRED = Self::new(3005, "connection expired");
        SUBSCRIPTION_EXPIRED = Self::new(3006, "subscription expired");
        SLOW = Self::new(3008, "slow");
        INSUFFICIENT_STATE = Self::new(3010, "insufficient state");
        NO_PONG = Self::new(3012, "no pong");
        TOO_MANY_REQUESTS = Self::new(3013, "too many requests");
        INVALID_TOKEN = Self::new(3500, "invalid token");
        BAD_REQUEST = Self::new(3501, "bad request");
        STALE = Self::new(3502, "stale");
        FORCED = Self::new(3503, "force disconnect");
        CONNECTION_LIMIT = Self::new(3504, "connection limit");
        INAPPROPRIATE_PROTOCOL = Self::new(3506, "inappropriate protocol");
        NOT_AVAILABLE = Self::new(3508, "not available");
    }
}

impl Disconnect {
    /// The answer to a client that closes the connection.
    pub const NORMAL: Self = Self::new(1000, "");

    /// A disconnect that the app chose. WebSocket leaves only the codes from 3000 to 4999 to
    /// applications, and a client would take others for a broken connection.
    pub fn of_app(code: u32, reason: Option<String>) -> Option<Self> {
        let code = u16::try_from(code).ok();
        Some(Self {
            code: code.filter(|code| (3000..5000).contains(code))?,
            reason: reason.unwrap_or_default().into(),
        })
    }

    const fn new(code: u16, reason: &'static str) -> Self {
        Self {
            code,
            reason: Cow::Borrowed(reason),
        }
    }
}

/// An error that the backend chose.
#[derive(Deserialize)]
struct ErrorFields {
    code: u32,
    message: Option<String>,
    temporary: Option<bool>,
}

impl From<ErrorFields> for ClientError {
    fn from(fields: ErrorFields) -> Self {
        Self {
            code: fields.code,
            message: fields.message.unwrap_or_default().into(),
            is_temporary: fields.temporary.unwrap_or_default(),
        }
    }
}

#[derive(Deserialize)]
struct DisconnectFields {
    code: u32,
    reason: Option<String>,
}

impl TryFrom<DisconnectFields> for Disconnect {
    type Error = &'static str;

    fn try_from(fields: DisconnectFields) -> Result<Self, Self::Error> {
        let disconnect = Self::of_app(fields.code, fields.reason);
        disconnect.ok_or("invalid code, expected one from 3000 to 4999")
    }
}

/// Why the server ends a subscription. Clients subscribe again after codes from 2500.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsubscribe {
    pub code: u32,
    pub reason: &'static str,
}

impl Unsubscribe {
    pub const SERVER: Self = Self::new(2000, "server unsubscribe");
    pub const INSUFFICIENT_STATE: Self = Self::new(2500, "insufficient state");
    pub const EXPIRED: Self = Self::new(2501, "subscription expired");

    const fn new(code: u32, reason: &'static str) -> Self {
        Self { code, reason }
    }
}

/// How a command can fail that somebody else decides on, such as the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Error(ClientError),
    Disconnect(Disconnect),
}

impl Refusal {
    /// The answer to a client that came with a token. SDKs only ask the app for another one when
    /// they hear that the token is over, and give up when it is something in the token.
    pub fn for_token(self) -> Self {
        if self == ClientError::EXPIRED.into() {
            return ClientError::TOKEN_EXPIRED.into();
        }
        self
    }
}

impl From<ClientError> for Refusal {
    fn from(error: ClientError) -> Self {
        Self::Error(error)
    }
}

impl From<Disconnect> for Refusal {
    fn from(disconnect: Disconnect) -> Self {
        Self::Disconnect(disconnect)
    }
}

/// Whether the server itself has an error or a disconnect with this code. The backend can choose
/// any other.
pub fn is_own(code: u32) -> bool {
    let errors = ClientError::OWN.iter().map(|error| error.code);
    let disconnects = Disconnect::OWN.iter().map(|end| end.code.into());
    errors.chain(disconnects).any(|own| own == code)
}
