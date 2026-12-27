use std::sync::Arc;

use crate::{
    codes::Disconnect,
    protocol::{DisconnectPush, Encoding, NotJson, Push, Reply},
    websocket::{self, MAX_HEADER_LEN, OpCode},
};

/// How the bytes that a client receives look: its transport together with its encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    WebSocketJson,
    WebSocketProtobuf,
    HttpStreamJson,
    HttpStreamProtobuf,
    /// Server-Sent Events, which can only carry text.
    SseJson,
}

impl Wire {
    pub const ALL: [Self; 5] = [
        Self::WebSocketJson,
        Self::WebSocketProtobuf,
        Self::HttpStreamJson,
        Self::HttpStreamProtobuf,
        Self::SseJson,
    ];

    pub fn encoding(self) -> Encoding {
        match self {
            Self::WebSocketJson | Self::HttpStreamJson | Self::SseJson => Encoding::Json,
            Self::WebSocketProtobuf | Self::HttpStreamProtobuf => Encoding::Protobuf,
        }
    }

    /// The name of the transport for the backend.
    pub fn transport(self) -> &'static str {
        match self {
            Self::WebSocketJson | Self::WebSocketProtobuf => "websocket",
            Self::HttpStreamJson | Self::HttpStreamProtobuf => "http_stream",
            Self::SseJson => "sse",
        }
    }
}

/// Bytes that are ready to be sent: a message with what its transport puts around it.
#[derive(Clone, Debug)]
pub struct Frame {
    /// One block of memory, also when several shards share it.
    bytes: Arc<[u8]>,
    /// Whether the client has asked for it with a command.
    is_reply: bool,
}

impl Frame {
    pub fn reply(wire: Wire, reply: &Reply) -> Result<Self, NotJson> {
        let mut buffer = Vec::with_capacity(256);
        let (before, after): (&[u8], &[u8]) = match wire {
            Wire::WebSocketJson | Wire::WebSocketProtobuf => (&[0; MAX_HEADER_LEN], b""),
            Wire::HttpStreamJson => (b"", b"\n"),
            Wire::HttpStreamProtobuf => (b"", b""),
            Wire::SseJson => (b"data: ", b"\n\n"),
        };
        buffer.extend_from_slice(before);
        wire.encoding().write_reply(reply, &mut buffer)?;
        buffer.extend_from_slice(after);
        // Many small frames may wait for a client, so each gets only the memory that it needs. To copy
        // it costs less than to shrink the buffer.
        let bytes = match wire {
            Wire::WebSocketJson => websocket_frame(OpCode::Text, &mut buffer),
            Wire::WebSocketProtobuf => websocket_frame(OpCode::Binary, &mut buffer),
            Wire::HttpStreamJson | Wire::HttpStreamProtobuf | Wire::SseJson => {
                buffer.as_slice().into()
            }
        };
        let is_reply = reply.id != 0;
        Ok(Self { bytes, is_reply })
    }

    /// A control frame of WebSocket.
    pub fn control(op_code: OpCode, payload: &[u8]) -> Self {
        let mut buffer = [&[0; MAX_HEADER_LEN], payload].concat();
        Self {
            bytes: websocket_frame(op_code, &mut buffer),
            is_reply: false,
        }
    }

    /// The last frame of a connection. It tells the client why the connection ends.
    pub fn disconnect(wire: Wire, disconnect: &Disconnect) -> Self {
        if matches!(wire, Wire::WebSocketJson | Wire::WebSocketProtobuf) {
            let payload = websocket::close_payload(disconnect.code, &disconnect.reason);
            return Self::control(OpCode::Close, &payload);
        }
        let push = Push {
            disconnect: Some(DisconnectPush {
                code: disconnect.code.into(),
                reason: disconnect.reason.clone().into_owned(),
            }),
            ..Push::default()
        };
        Self::reply(wire, &push.into()).expect("a disconnect has no payload")
    }

    pub fn as_bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    pub fn is_reply(&self) -> bool {
        self.is_reply
    }
}

/// Takes a message with room for the longest header in front of it.
fn websocket_frame(op_code: OpCode, buffer: &mut [u8]) -> Arc<[u8]> {
    let mut header = [0; MAX_HEADER_LEN];
    let header_len = websocket::write_header(op_code, buffer.len() - MAX_HEADER_LEN, &mut header);
    let start = MAX_HEADER_LEN - header_len;
    buffer[start..MAX_HEADER_LEN].copy_from_slice(&header[..header_len]);
    buffer[start..].into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(wire: Wire) -> Arc<[u8]> {
        let reply = Reply {
            id: 1,
            ..Reply::default()
        };
        Frame::reply(wire, &reply).unwrap().as_bytes().clone()
    }

    #[test]
    fn a_message_looks_as_its_transport_needs_it() {
        for (wire, bytes) in [
            (Wire::WebSocketJson, b"\x81\x08{\"id\":1}".as_slice()),
            (Wire::WebSocketProtobuf, b"\x82\x03\x02\x08\x01"),
            (Wire::HttpStreamJson, b"{\"id\":1}\n"),
            (Wire::HttpStreamProtobuf, b"\x02\x08\x01"),
            (Wire::SseJson, b"data: {\"id\":1}\n\n"),
        ] {
            assert_eq!(&*frame(wire), bytes, "{wire:?}");
        }
    }

    #[test]
    fn every_transport_can_tell_the_reason_of_a_disconnect() {
        let bytes = |wire| {
            Frame::disconnect(wire, &Disconnect::STALE)
                .as_bytes()
                .clone()
        };
        assert_eq!(
            *bytes(Wire::WebSocketProtobuf),
            b"\x88\x07\x0D\xAEstale"[..]
        );
        assert_eq!(
            *bytes(Wire::SseJson),
            b"data: {\"push\":{\"disconnect\":{\"code\":3502,\"reason\":\"stale\"}}}\n\n"[..]
        );
    }
}
