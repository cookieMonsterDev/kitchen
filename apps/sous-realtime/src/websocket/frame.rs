use std::ops::Range;

use crate::codes::Disconnect;

/// The longest header of a frame that a server sends.
pub const MAX_HEADER_LEN: usize = 10;

/// The longest payload of a control frame, and the longest that needs no extended length.
const MAX_SHORT_PAYLOAD_LEN: usize = 125;

const FINAL_BIT: u8 = 0x80;
const RESERVED_BITS: u8 = 0x70;
const OP_CODE_BITS: u8 = 0x0F;
const MASKED_BIT: u8 = 0x80;

/// In place of a length: the length is in the next two or eight bytes.
const TWO_BYTE_LEN: u8 = 126;
const EIGHT_BYTE_LEN: u8 = 127;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpCode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl OpCode {
    fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }

    pub fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// A frame from a client.
#[derive(Debug, PartialEq, Eq)]
pub struct Incoming {
    pub op_code: OpCode,
    pub is_final: bool,
    /// Where the payload is in the buffer that was read. The frame ends with it.
    pub payload: Range<usize>,
}

/// Reads the frame at the start of `buffer`, and unmasks its payload there. Returns `None` while it is incomplete, and then
/// leaves the buffer as it was, so that it can be read again with more bytes.
///
/// A frame that is too large is an error as soon as its length is known.
pub fn read(buffer: &mut [u8], max_payload_len: usize) -> Result<Option<Incoming>, Disconnect> {
    let Some((&[first, second], rest)) = buffer.split_first_chunk() else {
        return Ok(None);
    };
    let op_code = OpCode::from_bits(first & OP_CODE_BITS).ok_or(Disconnect::PROTOCOL_ERROR)?;
    let is_final = first & FINAL_BIT != 0;
    let short_len = second & !MASKED_BIT;
    let is_valid_control = is_final && usize::from(short_len) <= MAX_SHORT_PAYLOAD_LEN;
    if first & RESERVED_BITS != 0
        || second & MASKED_BIT == 0
        || (op_code.is_control() && !is_valid_control)
    {
        return Err(Disconnect::PROTOCOL_ERROR);
    }

    let (key_start, payload_len) = match short_len {
        TWO_BYTE_LEN => {
            let Some(len) = rest.first_chunk() else {
                return Ok(None);
            };
            let len = u16::from_be_bytes(*len);
            if usize::from(len) <= MAX_SHORT_PAYLOAD_LEN {
                return Err(Disconnect::PROTOCOL_ERROR);
            }
            (4, u64::from(len))
        }
        EIGHT_BYTE_LEN => {
            let Some(len) = rest.first_chunk() else {
                return Ok(None);
            };
            let len = u64::from_be_bytes(*len);
            if len <= u64::from(u16::MAX) || len > i64::MAX as u64 {
                return Err(Disconnect::PROTOCOL_ERROR);
            }
            (10, len)
        }
        len => (2, u64::from(len)),
    };
    let payload_len = usize::try_from(payload_len)
        .ok()
        .filter(|len| *len <= max_payload_len)
        .ok_or(Disconnect::TOO_LARGE)?;

    let Some((key, rest)) = buffer[key_start..].split_first_chunk_mut() else {
        return Ok(None);
    };
    let Some(payload) = rest.get_mut(..payload_len) else {
        return Ok(None);
    };
    unmask(payload, *key);
    let payload_start = key_start + key.len();
    Ok(Some(Incoming {
        op_code,
        is_final,
        payload: payload_start..payload_start + payload_len,
    }))
}

/// Works on eight bytes at a time, which the compiler turns into vector instructions.
fn unmask(payload: &mut [u8], key: [u8; 4]) {
    let [a, b, c, d] = key;
    let wide_key = u64::from_ne_bytes([a, b, c, d, a, b, c, d]);
    let (words, tail) = payload.as_chunks_mut();
    for word in words {
        *word = (u64::from_ne_bytes(*word) ^ wide_key).to_ne_bytes();
    }
    for (byte, key) in tail.iter_mut().zip(key.into_iter().cycle()) {
        *byte ^= key;
    }
}

/// Writes the header of an unfragmented frame, and returns its length.
pub fn write_header(
    op_code: OpCode,
    payload_len: usize,
    header: &mut [u8; MAX_HEADER_LEN],
) -> usize {
    let len = (payload_len as u64).to_be_bytes();
    header[0] = FINAL_BIT | op_code as u8;
    if payload_len <= MAX_SHORT_PAYLOAD_LEN {
        header[1] = len[7];
        2
    } else if payload_len <= usize::from(u16::MAX) {
        header[1] = TWO_BYTE_LEN;
        header[2..4].copy_from_slice(&len[6..]);
        4
    } else {
        header[1] = EIGHT_BYTE_LEN;
        header[2..].copy_from_slice(&len);
        10
    }
}

/// The payload of a close frame. A reason of more than 123 bytes is cut at a character.
pub fn close_payload(code: u16, reason: &str) -> Vec<u8> {
    let code = code.to_be_bytes();
    let reason_len = reason.floor_char_boundary(MAX_SHORT_PAYLOAD_LEN - code.len());
    [&code, &reason.as_bytes()[..reason_len]].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];
    const NO_LIMIT: usize = usize::MAX;

    /// A frame from a client, with the shortest form of the length.
    fn masked(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut header = [0; MAX_HEADER_LEN];
        let header_len = write_header(OpCode::Text, payload.len(), &mut header);
        header[0] = first;
        header[1] |= MASKED_BIT;
        let payload: Vec<u8> = payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ KEY[index % 4])
            .collect();
        [&header[..header_len], &KEY, &payload].concat()
    }

    fn header(op_code: OpCode, payload_len: usize) -> Vec<u8> {
        let mut header = [0; MAX_HEADER_LEN];
        let len = write_header(op_code, payload_len, &mut header);
        header[..len].to_vec()
    }

    /// Reads a complete frame, after every shorter start of it.
    fn read_split(frame: &[u8]) -> (Incoming, Vec<u8>) {
        for len in 0..frame.len() {
            let mut start = frame[..len].to_vec();
            assert_eq!(read(&mut start, NO_LIMIT), Ok(None), "{len} bytes");
            assert_eq!(start, frame[..len], "{len} bytes");
        }
        let mut buffer = frame.to_vec();
        let incoming = read(&mut buffer, NO_LIMIT).unwrap().unwrap();
        let payload = buffer[incoming.payload.clone()].to_vec();
        (incoming, payload)
    }

    /// RFC 6455, section 5.7.
    #[test]
    fn reads_the_examples_of_the_standard() {
        let frame = [
            0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
        ];
        let expected = |op_code| Incoming {
            op_code,
            is_final: true,
            payload: 6..11,
        };
        assert_eq!(
            read_split(&frame),
            (expected(OpCode::Text), b"Hello".to_vec())
        );

        let mut pong = frame;
        pong[0] = 0x8a;
        assert_eq!(
            read_split(&pong),
            (expected(OpCode::Pong), b"Hello".to_vec())
        );
    }

    /// RFC 6455, section 5.7.
    #[test]
    fn writes_the_headers_of_the_standard() {
        assert_eq!(header(OpCode::Text, 5), [0x81, 0x05]);
        assert_eq!(header(OpCode::Ping, 5), [0x89, 0x05]);
        assert_eq!(header(OpCode::Binary, 256), [0x82, 0x7E, 0x01, 0x00]);
        assert_eq!(
            header(OpCode::Binary, 65536),
            [0x82, 0x7F, 0, 0, 0, 0, 0, 1, 0, 0]
        );
    }

    #[test]
    fn writes_the_shortest_length() {
        assert_eq!(header(OpCode::Close, 0), [0x88, 0]);
        assert_eq!(header(OpCode::Pong, 125), [0x8A, 125]);
        assert_eq!(header(OpCode::Text, 126), [0x81, 126, 0, 126]);
        assert_eq!(header(OpCode::Text, 65535), [0x81, 126, 0xff, 0xff]);
    }

    #[test]
    fn reads_the_parts_of_a_message() {
        let (start, payload) = read_split(&masked(0x01, b"Hel"));
        assert_eq!((start.op_code, start.is_final), (OpCode::Text, false));
        assert_eq!(payload, b"Hel");
        let (end, payload) = read_split(&masked(0x80, b"lo"));
        assert_eq!((end.op_code, end.is_final), (OpCode::Continuation, true));
        assert_eq!(payload, b"lo");
    }

    #[test]
    fn reads_payloads_of_every_length() {
        for len in (0..=140).chain([1000]) {
            let expected: Vec<u8> = (0..len).map(|index| index as u8).collect();
            let (incoming, payload) = read_split(&masked(0x82, &expected));
            assert_eq!(incoming.op_code, OpCode::Binary);
            assert_eq!(payload, expected);
        }
        for len in [65535, 65536] {
            let expected = vec![7; len];
            let mut frame = masked(0x82, &expected);
            let incoming = read(&mut frame, len).unwrap().unwrap();
            assert_eq!(incoming.payload.end, frame.len());
            assert_eq!(frame[incoming.payload], expected);
        }
    }

    #[test]
    fn leaves_the_next_frame_alone() {
        let second = masked(0x89, b"second");
        let mut buffer = [masked(0x81, b"first"), second.clone()].concat();
        let first = read(&mut buffer, NO_LIMIT).unwrap().unwrap();
        assert_eq!(buffer[first.payload.end..], second);
        assert_eq!(buffer[first.payload], *b"first");
    }

    #[test]
    fn refuses_frames_that_break_the_rules() {
        let long_ping = masked(0x89, &[0; 126]);
        for (frame, reason) in [
            (&[0x81, 0x05][..], "a frame without a mask"),
            (&[0xC1, 0x80], "the first reserved bit"),
            (&[0xA1, 0x80], "the second reserved bit"),
            (&[0x91, 0x80], "the third reserved bit"),
            (&[0x83, 0x80], "an unknown data frame"),
            (&[0x87, 0x80], "an unknown data frame"),
            (&[0x8B, 0x80], "an unknown control frame"),
            (&[0x8F, 0x80], "an unknown control frame"),
            (&[0x08, 0x80], "a fragmented close"),
            (&[0x09, 0x80], "a fragmented ping"),
            (&[0x0A, 0x80], "a fragmented pong"),
            (&long_ping, "a ping of more than 125 bytes"),
            (&[0x88, 0xFF], "a close with a length of eight bytes"),
            (&[0x81, 0xFE, 0, 125], "125 in two bytes"),
            (
                &[0x81, 0xFF, 0, 0, 0, 0, 0, 0, 0xff, 0xff],
                "65535 in eight bytes",
            ),
            (
                &[0x81, 0xFF, 0x80, 0, 0, 0, 0, 0, 0, 0],
                "a length with the top bit",
            ),
        ] {
            let mut buffer = frame.to_vec();
            let result = read(&mut buffer, NO_LIMIT);
            assert_eq!(result, Err(Disconnect::PROTOCOL_ERROR), "{reason}");
            assert_eq!(buffer, frame, "{reason}");
        }
    }

    #[test]
    fn refuses_a_large_frame_before_its_payload_arrives() {
        for (header, len) in [
            (&[0x81, 0x80 | 100][..], 100),
            (&[0x81, 0xFE, 1, 0], 256),
            (&[0x81, 0xFF, 0, 0, 0, 0, 0, 1, 0, 0], 65536),
        ] {
            let mut buffer = header.to_vec();
            assert_eq!(read(&mut buffer, len - 1), Err(Disconnect::TOO_LARGE));
            assert_eq!(read(&mut buffer, len), Ok(None));
        }
        let mut largest = [0x81, 0xFF, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        assert_eq!(read(&mut largest, 65536), Err(Disconnect::TOO_LARGE));
        assert_eq!(read(&mut largest, NO_LIMIT), Ok(None));
    }

    #[test]
    fn cuts_the_reason_of_a_close_at_a_character() {
        assert_eq!(close_payload(1000, ""), [0x03, 0xE8]);
        assert_eq!(close_payload(3501, "bad request"), b"\x0D\xADbad request");
        assert_eq!(close_payload(3000, &"a".repeat(200)).len(), 125);
        // The 62nd character would end at byte 124 of the reason.
        let payload = close_payload(3000, &"é".repeat(62));
        assert_eq!(payload[2..], *"é".repeat(61).as_bytes());
    }
}
