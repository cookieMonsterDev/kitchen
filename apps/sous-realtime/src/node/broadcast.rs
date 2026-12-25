use std::sync::OnceLock;

use bytes::Bytes;

use crate::{
    frame::Frame,
    protocol::{ClientInfo, Encoding, NotJson, Publication, Push, Reply},
};

/// A message for all subscribers of a channel. It is encoded at most once for each encoding, and
/// all connections send the same bytes.
pub struct Broadcast {
    message: Reply,
    /// About how much memory it takes.
    size: usize,
    json: OnceLock<Option<Frame>>,
    protobuf: OnceLock<Option<Frame>>,
}

impl Broadcast {
    pub fn publication(channel: &str, data: Bytes, info: Option<ClientInfo>) -> Self {
        let size = size_of::<Self>() + channel.len() + data.len();
        let push = Push {
            channel: channel.to_owned(),
            publication: Some(Publication {
                data,
                info,
                ..Publication::default()
            }),
            ..Push::default()
        };
        Self {
            message: Reply {
                push: Some(push),
                ..Reply::default()
            },
            size,
            json: OnceLock::new(),
            protobuf: OnceLock::new(),
        }
    }

    pub fn channel(&self) -> &str {
        let push = self.message.push.as_ref();
        push.map_or("", |push| push.channel.as_str())
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn frame(&self, encoding: Encoding) -> Result<Frame, NotJson> {
        let cell = match encoding {
            Encoding::Json => &self.json,
            Encoding::Protobuf => &self.protobuf,
        };
        cell.get_or_init(|| Frame::reply(encoding, &self.message).ok())
            .clone()
            .ok_or(NotJson)
    }
}
