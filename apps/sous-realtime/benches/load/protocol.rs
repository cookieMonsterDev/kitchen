//! The part of Centrifugo's client protocol that the generator needs. It shares nothing with the
//! server, so a mistake there cannot hide here too.

use prost::Message as _;

use crate::payload::{self, Stamp};

/// The Protobuf messages, with the field numbers of the schema.
mod schema {
    #[derive(prost::Message)]
    pub struct Command {
        #[prost(uint64, tag = "1")]
        pub id: u64,
        #[prost(message, optional, tag = "4")]
        pub connect: Option<Connect>,
        #[prost(message, optional, tag = "5")]
        pub subscribe: Option<Subscribe>,
        #[prost(message, optional, tag = "7")]
        pub publish: Option<Publish>,
    }

    #[derive(prost::Message)]
    pub struct Connect {}

    #[derive(prost::Message)]
    pub struct Subscribe {
        #[prost(string, tag = "1")]
        pub channel: String,
    }

    #[derive(prost::Message)]
    pub struct Publish {
        #[prost(string, tag = "1")]
        pub channel: String,
        #[prost(bytes = "vec", tag = "2")]
        pub data: Vec<u8>,
    }

    /// Only what tells an answer to a command from other messages.
    #[derive(prost::Message)]
    pub struct Reply {
        #[prost(uint64, tag = "1")]
        pub id: u64,
        #[prost(message, optional, tag = "2")]
        pub error: Option<Error>,
    }

    #[derive(prost::Message)]
    pub struct Error {
        #[prost(uint32, tag = "1")]
        pub code: u32,
        #[prost(string, tag = "2")]
        pub message: String,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Encoding {
    Json,
    Protobuf,
}

#[derive(Debug, PartialEq)]
pub enum Message {
    Ping,
    Publication(Stamp),
    Reply { id: u64, error: Option<String> },
    Unexpected(String),
}

pub fn channel_name(channel: u64) -> String {
    format!("load-{channel}")
}

impl Encoding {
    pub fn op_code(self) -> u8 {
        match self {
            Self::Json => crate::frame::TEXT,
            Self::Protobuf => crate::frame::BINARY,
        }
    }

    pub fn subprotocol(self) -> Option<&'static str> {
        match self {
            Self::Json => None,
            Self::Protobuf => Some("centrifuge-protobuf"),
        }
    }

    pub fn pong(self) -> &'static [u8] {
        match self {
            Self::Json => b"{}",
            Self::Protobuf => &[0],
        }
    }

    pub fn connect(self, id: u64) -> Vec<u8> {
        match self {
            Self::Json => format!(r#"{{"id":{id},"connect":{{}}}}"#).into_bytes(),
            Self::Protobuf => protobuf(schema::Command {
                id,
                connect: Some(schema::Connect {}),
                ..Default::default()
            }),
        }
    }

    pub fn subscribe(self, id: u64, channel: &str) -> Vec<u8> {
        match self {
            Self::Json => {
                format!(r#"{{"id":{id},"subscribe":{{"channel":"{channel}"}}}}"#).into_bytes()
            }
            Self::Protobuf => protobuf(schema::Command {
                id,
                subscribe: Some(schema::Subscribe {
                    channel: channel.to_owned(),
                }),
                ..Default::default()
            }),
        }
    }

    pub fn publish(self, id: u64, channel: &str, stamp: Stamp, len: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(len + 64);
        match self {
            Self::Json => {
                let start = format!(r#"{{"id":{id},"publish":{{"channel":"{channel}","data":"#);
                data.extend(start.bytes());
                payload::write(stamp, len, &mut data);
                data.extend(b"}}");
                data
            }
            Self::Protobuf => {
                payload::write(stamp, len, &mut data);
                protobuf(schema::Command {
                    id,
                    publish: Some(schema::Publish {
                        channel: channel.to_owned(),
                        data,
                    }),
                    ..Default::default()
                })
            }
        }
    }
}

/// Reads the messages of a frame. All publications of a scenario are alike, so it looks for the
/// payload where the last one had it, and parses only what differs.
pub struct Reader {
    encoding: Encoding,
    payload_len: usize,
    payload_start: usize,
}

impl Reader {
    pub fn new(encoding: Encoding, payload_len: usize) -> Self {
        Self {
            encoding,
            payload_len,
            payload_start: 0,
        }
    }

    pub fn read(&mut self, frame: &[u8], visit: impl FnMut(Message)) {
        match self.encoding {
            Encoding::Json => self.read_json(frame, visit),
            Encoding::Protobuf => self.read_protobuf(frame, visit),
        }
    }

    fn read_json(&mut self, frame: &[u8], mut visit: impl FnMut(Message)) {
        let mut rest = frame;
        while !rest.is_empty() {
            let stamp = payload::read_at(rest, self.payload_start);
            // A payload has no line breaks, so the search for the next can start after it.
            let known_len = stamp.map_or(0, |_| self.payload_start + self.payload_len);
            let end = rest.iter().skip(known_len).position(|&byte| byte == b'\n');
            let end = end.map_or(rest.len(), |position| known_len + position);
            let line = &rest[..end];
            visit(match stamp {
                Some(stamp) => Message::Publication(stamp),
                None => self.read_unlike(line, read_json_reply),
            });
            rest = rest.get(end + 1..).unwrap_or_default();
        }
    }

    fn read_protobuf(&mut self, frame: &[u8], mut visit: impl FnMut(Message)) {
        let mut rest = frame;
        while !rest.is_empty() {
            let len = prost::decode_length_delimiter(&mut rest).ok();
            let Some((message, others)) = len.and_then(|len| rest.split_at_checked(len)) else {
                return visit(Message::Unexpected("a message is cut off".to_owned()));
            };
            rest = others;
            visit(match payload::read_at(message, self.payload_start) {
                Some(stamp) => Message::Publication(stamp),
                None => self.read_unlike(message, read_protobuf_reply),
            });
        }
    }

    fn read_unlike(&mut self, message: &[u8], read_reply: fn(&[u8]) -> Message) -> Message {
        if let Some(start) = payload::find(message) {
            self.payload_start = start;
            if let Some(stamp) = payload::read_at(message, start) {
                return Message::Publication(stamp);
            }
        }
        read_reply(message)
    }
}

fn read_json_reply(line: &[u8]) -> Message {
    if line == b"{}" {
        return Message::Ping;
    }
    let reply: serde_json::Value = serde_json::from_slice(line).unwrap_or_default();
    match reply["id"].as_u64() {
        Some(id) => Message::Reply {
            id,
            error: reply.get("error").map(ToString::to_string),
        },
        None => Message::Unexpected(String::from_utf8_lossy(line).into_owned()),
    }
}

fn read_protobuf_reply(message: &[u8]) -> Message {
    if message.is_empty() {
        return Message::Ping;
    }
    match schema::Reply::decode(message) {
        Ok(reply) if reply.id != 0 => Message::Reply {
            id: reply.id,
            error: reply.error.map(|error| format!("{error:?}")),
        },
        _ => Message::Unexpected(format!("{message:?}")),
    }
}

/// A command with its length in front of it.
fn protobuf(command: schema::Command) -> Vec<u8> {
    command.encode_length_delimited_to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = 100;

    fn read_all(reader: &mut Reader, frame: &[u8]) -> Vec<Message> {
        let mut messages = Vec::new();
        reader.read(frame, |message| messages.push(message));
        messages
    }

    fn data(number: u64) -> (Stamp, String) {
        let stamp = Stamp {
            due_at: 1_000_000 + number,
            number,
        };
        let mut data = Vec::new();
        payload::write(stamp, LEN, &mut data);
        (stamp, String::from_utf8(data).unwrap())
    }

    #[test]
    fn reads_json_frames_with_several_messages() {
        let push = |number, channel, after| {
            let (stamp, data) = data(number);
            let line =
                format!(r#"{{"push":{{"channel":"{channel}","pub":{{"data":{data}{after}}}}}}}"#);
            (Message::Publication(stamp), line)
        };
        let (first, first_line) = push(1, "load-1", "");
        let (second, second_line) = push(2, "load-1", r#","offset":7"#);
        let (third, third_line) = push(3, "load-1000", "");
        let reply = r#"{"id":4,"publish":{}}"#;
        let refusal = r#"{"id":5,"error":{"code":103,"message":"permission denied"}}"#;
        let join = r#"{"push":{"channel":"load-1","join":{}}}"#;
        let lines = [
            &first_line,
            &second_line,
            "{}",
            reply,
            &third_line,
            refusal,
            join,
        ];
        let expected = [
            first,
            second,
            Message::Ping,
            Message::Reply { id: 4, error: None },
            third,
            Message::Reply {
                id: 5,
                error: Some(r#"{"code":103,"message":"permission denied"}"#.to_owned()),
            },
            Message::Unexpected(join.to_owned()),
        ];
        let mut reader = Reader::new(Encoding::Json, LEN);
        let frame = lines.join("\n");
        assert_eq!(read_all(&mut reader, frame.as_bytes()), expected);
        // Servers may end the last line too.
        let frame = frame + "\n";
        assert_eq!(read_all(&mut reader, frame.as_bytes()), expected);
    }

    /// A field with a number below 16 that holds a string, bytes or a message.
    fn field(number: u8, value: impl AsRef<[u8]>) -> Vec<u8> {
        [vec![number << 3 | 2], delimited(value)].concat()
    }

    fn delimited(value: impl AsRef<[u8]>) -> Vec<u8> {
        let value = value.as_ref();
        let mut bytes = Vec::new();
        prost::encode_length_delimiter(value.len(), &mut bytes).unwrap();
        [&bytes, value].concat()
    }

    #[test]
    fn reads_protobuf_frames_with_several_messages() {
        let (stamp, data) = data(300);
        let publication = field(4, data);
        let push = field(4, [field(2, "load-1"), field(4, publication)].concat());
        let reply = [&[8, 200, 1][..], &field(8, "")].concat();
        let error = [&[8, 103][..], &field(2, "denied")].concat();
        let refusal = [&[8, 9][..], &field(2, error)].concat();
        let messages = [&push, &push, &Vec::new(), &reply, &refusal];
        let mut frame = messages.map(delimited).concat();
        let expected = [
            Message::Publication(stamp),
            Message::Publication(stamp),
            Message::Ping,
            Message::Reply {
                id: 200,
                error: None,
            },
            Message::Reply {
                id: 9,
                error: Some(r#"Error { code: 103, message: "denied" }"#.to_owned()),
            },
        ];
        let mut reader = Reader::new(Encoding::Protobuf, LEN);
        assert_eq!(read_all(&mut reader, &frame), expected);
        frame.push(50);
        let messages = read_all(&mut reader, &frame);
        assert!(matches!(messages.last(), Some(Message::Unexpected(_))));
    }

    #[test]
    fn writes_commands_in_both_encodings() {
        let subscribe = Encoding::Json.subscribe(2, "load-1");
        assert_eq!(subscribe, br#"{"id":2,"subscribe":{"channel":"load-1"}}"#);
        let subscribe = Encoding::Protobuf.subscribe(2, "load-1");
        assert_eq!(subscribe, b"\x0c\x08\x02\x2a\x08\x0a\x06load-1");
        assert_eq!(Encoding::Protobuf.connect(1), [4, 8, 1, 34, 0]);

        let (stamp, data) = data(7);
        let publish = Encoding::Json.publish(3, "load-1", stamp, LEN);
        let expected = format!(r#"{{"id":3,"publish":{{"channel":"load-1","data":{data}}}}}"#);
        assert_eq!(publish, expected.as_bytes());
        let publish = Encoding::Protobuf.publish(3, "load-1", stamp, LEN);
        assert!(publish.ends_with(data.as_bytes()));
        assert_eq!(usize::from(publish[0]), publish.len() - 1);
    }
}
