//! WebSocket frames as a client reads and writes them.

pub const CONTINUATION: u8 = 0x0;
pub const TEXT: u8 = 0x1;
pub const BINARY: u8 = 0x2;
pub const CLOSE: u8 = 0x8;
pub const PING: u8 = 0x9;
pub const PONG: u8 = 0xA;

/// Not zero, because a server could skip work for such a mask that real clients cause.
const MASK: [u8; 4] = [0x37, 0xFA, 0x21, 0x3D];

#[derive(Debug, PartialEq)]
pub struct Frame<'a> {
    pub op_code: u8,
    pub is_final: bool,
    pub payload: &'a [u8],
}

/// Reads the frame at the start of the buffer, and returns it with its whole length. Returns
/// `None` while the frame is not complete.
pub fn read(buffer: &[u8]) -> Result<Option<(Frame<'_>, usize)>, String> {
    let &[first, second, ..] = buffer else {
        return Ok(None);
    };
    if second & 0x80 != 0 {
        return Err("the server sent a masked frame".to_owned());
    }
    if first & 0x70 != 0 {
        return Err("the server sent a frame of an extension".to_owned());
    }
    let (header_len, payload_len) = match second {
        126 => match buffer.get(2..4) {
            Some(len) => (4, usize::from(u16::from_be_bytes(len.try_into().unwrap()))),
            None => return Ok(None),
        },
        127 => match buffer.get(2..10) {
            Some(len) => (10, u64::from_be_bytes(len.try_into().unwrap()) as usize),
            None => return Ok(None),
        },
        len => (2, usize::from(len)),
    };
    let len = header_len + payload_len;
    let frame = buffer.get(header_len..len).map(|payload| Frame {
        op_code: first & 0x0F,
        is_final: first & 0x80 != 0,
        payload,
    });
    Ok(frame.map(|frame| (frame, len)))
}

/// Appends a complete frame with a mask, as a client must send it.
pub fn write(op_code: u8, payload: &[u8], out: &mut Vec<u8>) {
    out.push(0x80 | op_code);
    match payload.len() {
        len @ 0..=125 => out.push(0x80 | len as u8),
        len @ 126..=0xFFFF => {
            out.push(0x80 | 126);
            out.extend((len as u16).to_be_bytes());
        }
        len => {
            out.push(0x80 | 127);
            out.extend((len as u64).to_be_bytes());
        }
    }
    out.extend(MASK);
    out.extend(payload.iter().zip(MASK.iter().cycle()).map(|(a, b)| a ^ b));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_frame(op_code: u8, payload: &[u8]) -> Vec<u8> {
        let mut masked = Vec::new();
        write(op_code, payload, &mut masked);
        let header_len = masked.len() - payload.len() - MASK.len();
        let mut frame = masked[..header_len].to_vec();
        frame[1] &= 0x7F;
        frame.extend(payload);
        frame
    }

    #[test]
    fn reads_every_length_and_waits_for_the_rest() {
        for len in [0, 1, 125, 126, 0xFFFF, 0x10000] {
            let payload = vec![b'x'; len];
            let bytes = server_frame(TEXT, &payload);
            let (frame, read_len) = read(&bytes).unwrap().unwrap();
            assert_eq!((frame.op_code, frame.is_final), (TEXT, true));
            assert_eq!(frame.payload, payload);
            assert_eq!(read_len, bytes.len());
            for missing in 1..bytes.len().min(12) {
                assert_eq!(read(&bytes[..bytes.len() - missing]), Ok(None));
            }
        }
    }

    #[test]
    fn refuses_frames_that_a_server_must_not_send() {
        assert!(read(&[0x81, 0x80]).is_err());
        assert!(read(&[0xC1, 0x00]).is_err());
    }

    #[test]
    fn masks_the_example_of_the_rfc() {
        let mut out = Vec::new();
        write(TEXT, b"Hello", &mut out);
        assert_eq!(
            out,
            [
                0x81, 0x85, 0x37, 0xFA, 0x21, 0x3D, 0x7F, 0x9F, 0x4D, 0x51, 0x58
            ]
        );
    }
}
