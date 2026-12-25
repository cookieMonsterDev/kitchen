//! The data of a publication. It carries the number of the message and the time when it was
//! due, at a fixed place, so that a subscriber can read both without parsing JSON.

const START: &[u8] = br#"{"load":""#;
const END: &[u8] = br#""}"#;
const DIGITS: usize = 16;

pub const MIN_LEN: usize = START.len() + 2 * DIGITS + END.len();

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stamp {
    /// In nanoseconds since the start of the generator.
    pub due_at: u64,
    pub number: u64,
}

/// Appends a JSON object of this length.
pub fn write(stamp: Stamp, len: usize, out: &mut Vec<u8>) {
    let end = out.len() + len;
    out.extend(START);
    for value in [stamp.due_at, stamp.number] {
        let digits = (0..DIGITS).rev().map(|digit| (value >> (4 * digit)) & 0xF);
        out.extend(digits.map(|digit| b"0123456789abcdef"[digit as usize]));
    }
    out.resize(end - END.len(), b'x');
    out.extend(END);
}

/// Reads the stamp of a payload that starts at this place, if one does.
#[inline]
pub fn read_at(message: &[u8], start: usize) -> Option<Stamp> {
    let payload = message.get(start..start + MIN_LEN)?;
    let digits = payload.strip_prefix(START)?;
    Some(Stamp {
        due_at: read_number(&digits[..DIGITS]),
        number: read_number(&digits[DIGITS..2 * DIGITS]),
    })
}

/// Where the payload starts.
pub fn find(message: &[u8]) -> Option<usize> {
    message.windows(START.len()).position(|part| part == START)
}

fn read_number(digits: &[u8]) -> u64 {
    digits.iter().fold(0, |number, digit| {
        let is_letter = digit >> 6;
        number << 4 | u64::from((digit & 0xF) + 9 * is_letter)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_it_wrote() {
        let stamp = Stamp {
            due_at: 0x0123_4567_89AB_CDEF,
            number: u64::MAX - 5,
        };
        for len in [MIN_LEN, 128, 1000] {
            let mut message = b"before".to_vec();
            write(stamp, len, &mut message);
            assert_eq!(message.len(), 6 + len);
            assert_eq!(find(&message), Some(6));
            assert_eq!(read_at(&message, 6), Some(stamp));
            assert_eq!(read_at(&message, 5), None);
            assert_eq!(read_at(&message, message.len()), None);
            let data: serde_json::Value = serde_json::from_slice(&message[6..]).unwrap();
            assert!(data["load"].is_string());
        }
    }
}
