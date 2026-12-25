use std::sync::OnceLock;

use crate::{
    frame::{Frame, Wire},
    protocol::{NotJson, Push, Reply, StreamPosition},
};

/// A message for all subscribers of a channel. It is encoded at most once for each [`Wire`], and
/// all connections send the same bytes.
pub struct Broadcast {
    message: Reply,
    /// Where the channel is after it. Zero for what is not in the history.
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
            position,
            size: size_of::<Self>() + channel.len() + payload,
            frames: Default::default(),
        }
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
