//! The server side of WebSocket (RFC 6455), without extensions.
//!
//! It does no input or output. Frames are read in the buffer of the caller, so an idle connection
//! needs none.

mod frame;
mod handshake;

pub use frame::{MAX_HEADER_LEN, OpCode, close_payload, read, write_header};
pub use handshake::shake_hands;

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::protocol::{Encoding, Publication, Push, Reply};

    /// SplitMix64, with a fixed seed so that a failure repeats.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            mixed ^ (mixed >> 31)
        }

        fn below(&mut self, limit: usize) -> usize {
            (self.next() % limit as u64) as usize
        }

        fn byte(&mut self) -> u8 {
            self.next() as u8
        }

        fn mutate(&mut self, bytes: &mut Vec<u8>) {
            let start = self.below(bytes.len() + 1);
            let end = start + self.below(bytes.len() - start + 1);
            match self.below(5) {
                0 => bytes.truncate(start),
                1 => drop(bytes.drain(start..end)),
                2 => bytes.insert(start, self.byte()),
                3 => bytes.extend_from_within(start..end),
                _ => {
                    if let Some(byte) = bytes.get_mut(start) {
                        *byte ^= 1 << self.below(8);
                    }
                }
            }
        }
    }

    fn check_commands(encoding: Encoding, bytes: &[u8]) {
        let commands: Vec<_> = encoding.commands(bytes).collect();
        let (last, others) = commands.split_last().expect("a command or an error");
        assert!(others.iter().all(Result::is_ok));
        assert!(last.is_err() || !bytes.is_empty());
    }

    fn check_payload(bytes: &[u8]) {
        let publication = Publication {
            data: Bytes::copy_from_slice(bytes),
            ..Default::default()
        };
        let reply = Reply {
            push: Some(Push {
                publication: Some(publication),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut output = Vec::new();
        if Encoding::Json.write_reply(&reply, &mut output).is_ok() {
            assert!(!output.contains(&b'\n'));
            assert!(serde_json::from_slice::<serde::de::IgnoredAny>(&output).is_ok());
        } else {
            assert_eq!(output, b"");
        }
    }

    fn check_frame(bytes: &[u8]) {
        let mut buffer = bytes.to_vec();
        match read(&mut buffer, 100) {
            Ok(Some(incoming)) => {
                assert!(incoming.payload.end <= buffer.len());
                assert!(incoming.payload.len() <= 100);
            }
            Ok(None) | Err(_) => assert_eq!(buffer, bytes),
        }
    }

    #[test]
    fn no_input_makes_a_decoder_panic() {
        let samples: [&[u8]; 5] = [
            br#"{"id":1,"connect":{"token":"\u00e9","data":[1.5e3,null],"subs":{"a":{"offset":1}}}}
{"id":2,"publish":{"channel":"a","data":{"b": "c"}}}"#,
            b"{\"a\":\r\n [true, \"\\n\"]\n}",
            // The commands above in Protobuf, without the token.
            b"\x15\x08\x01\x22\x11\x12\x08[1.5e3,\x31\x1a\x05\x0a\x01a\x12\x00\x0d\x08\x02\x3a\x09\x0a\x01a\x12\x04null",
            b"\x81\x85\x37\xfa\x21\x3d\x7f\x9f\x4d\x51\x58",
            b"\x82\xfe\x00\x7e\x37\xfa\x21\x3d\x7f\x9f\x4d\x51\x58",
        ];
        let mut random = Random(0);
        for round in 0..20_000 {
            let mut bytes = if round % 4 == 0 {
                let len = random.below(64);
                (0..len).map(|_| random.byte()).collect()
            } else {
                samples[random.below(samples.len())].to_vec()
            };
            for _ in 0..random.below(4) {
                random.mutate(&mut bytes);
            }
            check_commands(Encoding::Json, &bytes);
            check_commands(Encoding::Protobuf, &bytes);
            check_payload(&bytes);
            check_frame(&bytes);
        }
    }
}
