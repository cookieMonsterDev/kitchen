use bytes::Bytes;

use crate::{
    protocol::{Encoding, NotJson, Reply},
    websocket::{self, MAX_HEADER_LEN, OpCode},
};

/// Bytes that are ready to be sent: a WebSocket header and the message behind it.
#[derive(Clone, Debug)]
pub struct Frame(Bytes);

impl Frame {
    pub fn reply(encoding: Encoding, reply: &Reply) -> Result<Self, NotJson> {
        let mut buffer = Vec::with_capacity(256);
        buffer.resize(MAX_HEADER_LEN, 0);
        encoding.write_reply(reply, &mut buffer)?;
        let op_code = match encoding {
            Encoding::Json => OpCode::Text,
            Encoding::Protobuf => OpCode::Binary,
        };
        Ok(Self::new(op_code, buffer))
    }

    pub fn control(op_code: OpCode, payload: &[u8]) -> Self {
        Self::new(op_code, [&[0; MAX_HEADER_LEN], payload].concat())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Takes a message with room for the longest header in front of it.
    fn new(op_code: OpCode, mut buffer: Vec<u8>) -> Self {
        let mut header = [0; MAX_HEADER_LEN];
        let header_len =
            websocket::write_header(op_code, buffer.len() - MAX_HEADER_LEN, &mut header);
        let start = MAX_HEADER_LEN - header_len;
        buffer[start..MAX_HEADER_LEN].copy_from_slice(&header[..header_len]);
        // Many small frames may wait for a client, and each would keep the room it did not need.
        buffer.shrink_to_fit();
        Self(Bytes::from(buffer).slice(start..))
    }
}
