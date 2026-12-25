use crate::config::{ACTIVITY, split};

/// A channel whose messages come from the server itself. Nobody publishes there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feed<'a> {
    /// What clients do in this channel.
    Activity(&'a str),
    /// The statuses of the users for whom each subscriber asks.
    Status,
}

/// The channel with the statuses.
pub const STATUS_CHANNEL: &str = "status";

/// The channel with the activities in another channel.
pub fn activity_channel(channel: &str) -> String {
    format!("{ACTIVITY}:{channel}")
}

impl<'a> Feed<'a> {
    /// What the name of the channel says, whether or not there is such a feed.
    pub fn of(channel: &'a str) -> Option<Self> {
        if channel == STATUS_CHANNEL {
            return Some(Self::Status);
        }
        let (namespace, name) = split(channel);
        (namespace == ACTIVITY).then_some(Self::Activity(name))
    }
}
