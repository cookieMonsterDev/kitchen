use std::num::{NonZeroU32, NonZeroUsize};

use kitchen_config::EnvReader;

use super::PREFIX;

/// How much clients may use. Without a limit where there is an `Option`, `None` allows any number.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Connections of the node.
    pub connections: Option<NonZeroU32>,
    /// Connections of one user.
    pub user_connections: Option<NonZeroU32>,
    /// Clients whose `connect` is handled at the same time, or whom the server subscribes again
    /// because a history is lost. Others wait for their turn.
    pub connects_in_progress: NonZeroUsize,
    /// Channels to which one connection may subscribe.
    pub subscriptions: NonZeroUsize,
    /// The largest message that a client may send, in bytes.
    pub message_bytes: NonZeroUsize,
    /// The longest name of a channel, in bytes.
    pub channel_name_bytes: NonZeroUsize,
    /// What may wait for one client before it counts as too slow, in bytes. Replies to its commands
    /// do not count.
    pub waiting_bytes: NonZeroUsize,
    /// Channels of which only the position in the history is remembered. When there are more, the
    /// one that was idle longest is forgotten.
    pub idle_channels: NonZeroUsize,
    /// The largest body of a request to the server API, in bytes. When the replies to a batch have
    /// reached it, its other calls are not made.
    pub api_request_bytes: NonZeroUsize,
    /// Commands of one connection.
    pub commands_per_second: NonZeroU32,
    /// Commands of all connections of one user.
    pub user_commands_per_second: NonZeroU32,
}

impl Default for Limits {
    fn default() -> Self {
        Self::read(&mut EnvReader::new(PREFIX, []))
    }
}

impl Limits {
    pub fn read(env: &mut EnvReader) -> Self {
        Self {
            connections: env.optional_parsed("MAX_CONNECTIONS"),
            user_connections: env.optional_parsed("MAX_CONNECTIONS_PER_USER"),
            connects_in_progress: env.parsed("MAX_CONNECTS_IN_PROGRESS", size(256)),
            subscriptions: env.parsed("MAX_SUBSCRIPTIONS", size(128)),
            message_bytes: env.parsed("MAX_MESSAGE_BYTES", size(64 * 1024)),
            channel_name_bytes: env.parsed("MAX_CHANNEL_NAME_BYTES", size(255)),
            waiting_bytes: env.parsed("MAX_WAITING_BYTES", size(1024 * 1024)),
            idle_channels: env.parsed("MAX_IDLE_CHANNELS", size(250_000)),
            // A thousand messages of 30 KB in one batch.
            api_request_bytes: env.parsed("MAX_API_REQUEST_BYTES", size(32 * 1024 * 1024)),
            commands_per_second: env.parsed("MAX_COMMANDS_PER_SECOND", number(1000)),
            user_commands_per_second: env.parsed("MAX_USER_COMMANDS_PER_SECOND", number(5000)),
        }
    }
}

pub fn size(default: usize) -> NonZeroUsize {
    NonZeroUsize::new(default).expect("a default is not zero")
}

fn number(default: u32) -> NonZeroU32 {
    NonZeroU32::new(default).expect("a default is not zero")
}
