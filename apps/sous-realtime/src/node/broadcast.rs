use std::sync::OnceLock;

use super::feed::STATUS_CHANNEL;
use crate::{
    frame::{Frame, Wire},
    protocol::{NotJson, Push, Reply, StreamPosition},
};

/// A message for all subscribers of a channel, or for all watchers of a user. It is encoded at most
/// once for each [`Wire`], and all connections send the same bytes.
pub struct Broadcast {
    message: Reply,
    /// The user whom it is about, if it is for the watchers.
    user: Option<Box<str>>,
    /// Where the channel is after it. Zero for what is not in the history. In a feed it is the number
    /// of the message, without an epoch.
    pub position: StreamPosition,
    /// About how much memory it takes.
    size: usize,
    frames: [OnceLock<Option<Frame>>; Wire::ALL.len()],
}

impl Broadcast {
    pub fn new(channel: &str, push: Push, position: StreamPosition) -> Self {
        let payload = push.publication.as_ref();
        let payload = payload.map_or(0, |publication| publication.data.len());
        Self {
            message: Reply {
                push: Some(Push {
                    channel: channel.to_owned(),
                    ..push
                }),
                ..Reply::default()
            },
            user: None,
            position,
            size: size_of::<Self>() + channel.len() + payload,
            frames: Default::default(),
        }
    }

    /// A status for the watchers of a user. They get it in the channel for statuses.
    pub fn about(user: &str, push: Push, position: StreamPosition) -> Self {
        Self {
            user: Some(user.into()),
            ..Self::new(STATUS_CHANNEL, push, position)
        }
    }

    /// The user whom it is about, if it is for the watchers and not for the subscribers of a channel.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    pub fn channel(&self) -> &str {
        let push = self.message.push.as_ref();
        push.map_or("", |push| push.channel.as_str())
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn is_join_or_leave(&self) -> bool {
        let push = self.message.push.as_ref();
        push.is_some_and(|push| push.join.is_some() || push.leave.is_some())
    }

    pub fn frame(&self, wire: Wire) -> Result<Frame, NotJson> {
        self.frames[wire as usize]
            .get_or_init(|| Frame::reply(wire, &self.message).ok())
            .clone()
            .ok_or(NotJson)
    }
}
