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
        #[prost(message, optional, tag = "6")]
        pub unsubscribe: Option<Unsubscribe>,
        #[prost(message, optional, tag = "7")]
        pub publish: Option<Publish>,
        #[prost(message, optional, tag = "13")]
        pub rpc: Option<Rpc>,
    }

    #[derive(prost::Message)]
    pub struct Connect {}

    #[derive(prost::Message)]
    pub struct Subscribe {
        #[prost(string, tag = "1")]
        pub channel: String,
        #[prost(bool, tag = "3")]
        pub recover: bool,
        #[prost(string, tag = "6")]
        pub epoch: String,
        #[prost(uint64, tag = "7")]
        pub offset: u64,
    }

    #[derive(prost::Message)]
    pub struct Unsubscribe {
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

    #[derive(prost::Message)]
    pub struct Rpc {
        #[prost(bytes = "vec", tag = "1")]
        pub data: Vec<u8>,
        #[prost(string, tag = "2")]
        pub method: String,
    }

    /// Only what tells an answer to a command from other messages, and what came of a
    /// subscription.
    #[derive(prost::Message)]
    pub struct Reply {
        #[prost(uint64, tag = "1")]
        pub id: u64,
        #[prost(message, optional, tag = "2")]
        pub error: Option<Error>,
        #[prost(message, optional, tag = "6")]
        pub subscribe: Option<Subscription>,
    }

    /// The payloads of its publications are read in another way.
    #[derive(prost::Message)]
    pub struct Subscription {
        #[prost(string, tag = "6")]
        pub epoch: String,
        #[prost(bool, tag = "8")]
        pub recovered: bool,
        #[prost(uint64, tag = "9")]
        pub offset: u64,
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
    /// Also one that a reply brings to a client that comes back.
    Publication(Stamp),
    /// So many clients have ended what they were doing.
    Ended(u64),
    Reply {
        id: u64,
        error: Option<String>,
        subscription: Option<Subscription>,
    },
    Unexpected(String),
}

#[derive(Debug, PartialEq)]
pub struct Subscription {
    /// Where the channel is.
    pub position: Position,
    /// Whether the client got everything that it had missed.
    pub is_recovered: bool,
}

/// How far a client is in the history of a channel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Position {
    pub offset: u64,
    pub epoch: String,
}

/// The data of a client that ends what it does. It has the form in which a server that knows about
/// activity tells it, and is about as long as `{"typing":false}`.
pub const ENDED: &[u8] = br#"{"ended":["x"]}"#;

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

    /// `since` is where a client was that comes back.
    pub fn subscribe(self, id: u64, channel: &str, since: Option<&Position>) -> Vec<u8> {
        match self {
            Self::Json => {
                let recovery = since.map(|Position { offset, epoch }| {
                    format!(r#","recover":true,"offset":{offset},"epoch":"{epoch}""#)
                });
                let recovery = recovery.unwrap_or_default();
                format!(r#"{{"id":{id},"subscribe":{{"channel":"{channel}"{recovery}}}}}"#)
                    .into_bytes()
            }
            Self::Protobuf => {
                let position = since.cloned().unwrap_or_default();
                protobuf(schema::Command {
                    id,
                    subscribe: Some(schema::Subscribe {
                        channel: channel.to_owned(),
                        recover: since.is_some(),
                        epoch: position.epoch,
                        offset: position.offset,
                    }),
                    ..Default::default()
                })
            }
        }
    }

    pub fn unsubscribe(self, id: u64, channel: &str) -> Vec<u8> {
        match self {
            Self::Json => {
                format!(r#"{{"id":{id},"unsubscribe":{{"channel":"{channel}"}}}}"#).into_bytes()
            }
            Self::Protobuf => protobuf(schema::Command {
                id,
                unsubscribe: Some(schema::Unsubscribe {
                    channel: channel.to_owned(),
                }),
                ..Default::default()
            }),
        }
    }

    pub fn publish(self, id: u64, channel: &str, write_data: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut data = Vec::with_capacity(256);
        match self {
            Self::Json => {
                let start = format!(r#"{{"id":{id},"publish":{{"channel":"{channel}","data":"#);
                data.extend(start.bytes());
                write_data(&mut data);
                data.extend(b"}}");
                data
            }
            Self::Protobuf => {
                write_data(&mut data);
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

    pub fn rpc(self, id: u64, method: &str, data: Vec<u8>) -> Vec<u8> {
        match self {
            Self::Json => {
                let start = format!(r#"{{"id":{id},"rpc":{{"method":"{method}","data":"#);
                [start.as_bytes(), &data, b"}}"].concat()
            }
            Self::Protobuf => protobuf(schema::Command {
                id,
                rpc: Some(schema::Rpc {
                    data,
                    method: method.to_owned(),
                }),
                ..Default::default()
            }),
        }
    }

    /// Whether a message answers a command. Servers write its ID first, which no push has.
    fn is_reply(self, message: &[u8]) -> bool {
        match self {
            Self::Json => message.starts_with(br#"{"id""#),
            Self::Protobuf => message.first() == Some(&(1 << 3)),
        }
    }
}

/// Reads the messages of a frame. All publications of most scenarios are alike, so it looks for the
/// payload where the last one had it, and parses only what differs.
pub struct Reader {
    encoding: Encoding,
    payload_len: usize,
    payload_start: usize,
    /// Whether the messages are about activity, and can have any number of payloads.
    is_about_activity: bool,
}

impl Reader {
    pub fn new(encoding: Encoding, payload_len: usize, is_about_activity: bool) -> Self {
        Self {
            encoding,
            payload_len,
            payload_start: 0,
            is_about_activity,
        }
    }

    /// Returns the number of messages, also of pings.
    pub fn read(&mut self, frame: &[u8], visit: impl FnMut(Message)) -> u64 {
        match self.encoding {
            Encoding::Json => self.read_json(frame, visit),
            Encoding::Protobuf => self.read_protobuf(frame, visit),
        }
    }

    fn read_json(&mut self, frame: &[u8], mut visit: impl FnMut(Message)) -> u64 {
        let (mut rest, mut messages) = (frame, 0);
        while !rest.is_empty() {
            messages += 1;
            let stamp = self.read_alike(rest);
            // A payload has no line breaks, so the search for the next can start after it.
            let known_len = stamp.map_or(0, |_| self.payload_start + self.payload_len);
            let end = rest.iter().skip(known_len).position(|&byte| byte == b'\n');
            let end = end.map_or(rest.len(), |position| known_len + position);
            match stamp {
                Some(stamp) => visit(Message::Publication(stamp)),
                None => self.read_unlike(&rest[..end], read_json_reply, &mut visit),
            }
            rest = rest.get(end + 1..).unwrap_or_default();
        }
        messages
    }

    fn read_protobuf(&mut self, frame: &[u8], mut visit: impl FnMut(Message)) -> u64 {
        let (mut rest, mut messages) = (frame, 0);
        while !rest.is_empty() {
            messages += 1;
            let len = prost::decode_length_delimiter(&mut rest).ok();
            let Some((message, others)) = len.and_then(|len| rest.split_at_checked(len)) else {
                visit(Message::Unexpected("a message is cut off".to_owned()));
                break;
            };
            rest = others;
            match self.read_alike(message) {
                Some(stamp) => visit(Message::Publication(stamp)),
                None => self.read_unlike(message, read_protobuf_reply, &mut visit),
            }
        }
        messages
    }

    /// Reads a publication that has its payload where the last one had it.
    fn read_alike(&self, message: &[u8]) -> Option<Stamp> {
        if self.is_about_activity || self.encoding.is_reply(message) {
            return None;
        }
        payload::read_at(message, self.payload_start)
    }

    fn read_unlike(
        &mut self,
        message: &[u8],
        read_reply: fn(&[u8]) -> Message,
        visit: &mut impl FnMut(Message),
    ) {
        let is_reply = self.encoding.is_reply(message);
        if is_reply {
            visit(read_reply(message));
        } else if !self.is_about_activity
            && let Some(start) = payload::find(message)
            && let Some(stamp) = payload::read_at(message, start)
        {
            self.payload_start = start;
            return visit(Message::Publication(stamp));
        }
        let mut is_known = is_reply;
        for stamp in payload::find_all(message) {
            is_known = true;
            visit(Message::Publication(stamp));
        }
        let ended = count_ended(message);
        if ended > 0 {
            visit(Message::Ended(ended));
        } else if !is_known {
            visit(read_reply(message));
        }
    }
}

/// How many IDs are in the list of those who have ended what they did.
fn count_ended(message: &[u8]) -> u64 {
    const START: &[u8] = br#""ended":["#;
    let start = message.windows(START.len()).position(|part| part == START);
    let list = start.map_or(&[][..], |start| &message[start + START.len()..]);
    let list = list.iter().take_while(|&&byte| byte != b']');
    list.filter(|&&byte| byte == b'"').count() as u64 / 2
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
            subscription: reply.get("subscribe").map(|result| Subscription {
                position: Position {
                    offset: result["offset"].as_u64().unwrap_or_default(),
                    epoch: result["epoch"].as_str().unwrap_or_default().to_owned(),
                },
                is_recovered: result["recovered"] == true,
            }),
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
            subscription: reply.subscribe.map(|result| Subscription {
                position: Position {
                    offset: result.offset,
                    epoch: result.epoch,
                },
                is_recovered: result.recovered,
            }),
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

    fn reply(id: u64, error: Option<&str>) -> Message {
        Message::Reply {
            id,
            error: error.map(str::to_owned),
            subscription: None,
        }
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
        let answer = r#"{"id":4,"publish":{}}"#;
        let refusal = r#"{"id":5,"error":{"code":103,"message":"permission denied"}}"#;
        let join = r#"{"push":{"channel":"load-1","join":{}}}"#;
        let lines = [
            &first_line,
            &second_line,
            "{}",
            answer,
            &third_line,
            refusal,
            join,
        ];
        let expected = [
            first,
            second,
            Message::Ping,
            reply(4, None),
            third,
            reply(5, Some(r#"{"code":103,"message":"permission denied"}"#)),
            Message::Unexpected(join.to_owned()),
        ];
        let mut reader = Reader::new(Encoding::Json, LEN, false);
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
        let answer = [&[8, 200, 1][..], &field(8, "")].concat();
        let error = [&[8, 103][..], &field(2, "denied")].concat();
        let refusal = [&[8, 9][..], &field(2, error)].concat();
        let messages = [&push, &push, &Vec::new(), &answer, &refusal];
        let mut frame = messages.map(delimited).concat();
        let expected = [
            Message::Publication(stamp),
            Message::Publication(stamp),
            Message::Ping,
            reply(200, None),
            reply(9, Some(r#"Error { code: 103, message: "denied" }"#)),
        ];
        let mut reader = Reader::new(Encoding::Protobuf, LEN, false);
        assert_eq!(read_all(&mut reader, &frame), expected);
        frame.push(50);
        let messages = read_all(&mut reader, &frame);
        assert!(matches!(messages.last(), Some(Message::Unexpected(_))));
    }

    /// What a client gets that comes back.
    fn recovered(stamps: [Stamp; 2]) -> Vec<Message> {
        let subscription = Subscription {
            position: Position {
                offset: 9,
                epoch: "e".to_owned(),
            },
            is_recovered: true,
        };
        let reply = Message::Reply {
            id: 2,
            error: None,
            subscription: Some(subscription),
        };
        let publications = stamps.map(Message::Publication);
        std::iter::once(reply).chain(publications).collect()
    }

    #[test]
    fn reads_what_a_client_has_missed_in_both_encodings() {
        let [(first, first_data), (second, second_data)] = [data(1), data(2)];
        let line = format!(
            r#"{{"id":2,"subscribe":{{"recoverable":true,"epoch":"e","publications":[{{"data":{first_data},"offset":8}},{{"data":{second_data},"offset":9}}],"recovered":true,"offset":9}}}}"#
        );
        let mut reader = Reader::new(Encoding::Json, LEN, false);
        let messages = read_all(&mut reader, line.as_bytes());
        assert_eq!(messages, recovered([first, second]));

        let publications = [first_data, second_data].map(|data| field(7, field(4, data)));
        let result = [
            field(6, "e"),
            publications.concat(),
            vec![8 << 3, 1, 9 << 3, 9],
        ];
        let message = [vec![8, 2], field(6, result.concat())].concat();
        let mut reader = Reader::new(Encoding::Protobuf, LEN, false);
        let messages = read_all(&mut reader, &delimited(message));
        assert_eq!(messages, recovered([first, second]));
    }

    #[test]
    fn reads_who_began_and_ended_an_activity() {
        let [(first, first_data), (second, second_data)] = [data(1), data(2)];
        let push = |data: &str| {
            format!(r#"{{"push":{{"channel":"activity:load-1","pub":{{"data":{data}}}}}}}"#)
        };
        let of_server = format!(
            r#"{{"typing":{{"count":2,"active":[{{"id":"a","data":{first_data}}},{{"id":"b","data":{second_data}}}],"ended":["c","d"]}}}}"#
        );
        let lines = [
            push(&of_server),
            push(r#"{"typing":{"count":0,"active":[],"ended":["c"]}}"#),
            push(str::from_utf8(ENDED).unwrap()),
            push(&first_data),
            r#"{"id":4,"rpc":{"data":{"lifetime_ms":1000}}}"#.to_owned(),
            "{}".to_owned(),
        ];
        let expected = [
            Message::Publication(first),
            Message::Publication(second),
            Message::Ended(2),
            Message::Ended(1),
            Message::Ended(1),
            Message::Publication(first),
            reply(4, None),
            Message::Ping,
        ];
        let mut reader = Reader::new(Encoding::Json, LEN, true);
        let mut messages = Vec::new();
        let frame = lines.join("\n");
        let count = reader.read(frame.as_bytes(), |message| messages.push(message));
        assert_eq!(messages, expected);
        assert_eq!(count, 6);
    }

    #[test]
    fn writes_commands_in_both_encodings() {
        let (json, protobuf) = (Encoding::Json, Encoding::Protobuf);
        let subscribe = json.subscribe(2, "load-1", None);
        assert_eq!(subscribe, br#"{"id":2,"subscribe":{"channel":"load-1"}}"#);
        let subscribe = protobuf.subscribe(2, "load-1", None);
        assert_eq!(subscribe, b"\x0c\x08\x02\x2a\x08\x0a\x06load-1");
        assert_eq!(protobuf.connect(1), [4, 8, 1, 34, 0]);

        let position = Position {
            offset: 5,
            epoch: "e".to_owned(),
        };
        let subscribe = json.subscribe(2, "c", Some(&position));
        let expected =
            br#"{"id":2,"subscribe":{"channel":"c","recover":true,"offset":5,"epoch":"e"}}"#;
        assert_eq!(subscribe, expected);
        let subscribe = protobuf.subscribe(2, "c", Some(&position));
        assert_eq!(
            subscribe,
            b"\x0e\x08\x02\x2a\x0a\x0a\x01c\x18\x01\x32\x01e\x38\x05"
        );

        let unsubscribe = json.unsubscribe(3, "c");
        assert_eq!(unsubscribe, br#"{"id":3,"unsubscribe":{"channel":"c"}}"#);
        let unsubscribe = protobuf.unsubscribe(3, "c");
        assert_eq!(unsubscribe, b"\x07\x08\x03\x32\x03\x0a\x01c");
        let rpc = json.rpc(4, "m", b"{}".to_vec());
        assert_eq!(rpc, br#"{"id":4,"rpc":{"method":"m","data":{}}}"#);
        let rpc = protobuf.rpc(4, "m", b"{}".to_vec());
        assert_eq!(rpc, b"\x0b\x08\x04\x6a\x07\x0a\x02{}\x12\x01m");

        let (stamp, data) = data(7);
        let write = |out: &mut Vec<u8>| payload::write(stamp, LEN, out);
        let publish = json.publish(3, "load-1", write);
        let expected = format!(r#"{{"id":3,"publish":{{"channel":"load-1","data":{data}}}}}"#);
        assert_eq!(publish, expected.as_bytes());
        let publish = protobuf.publish(3, "load-1", write);
        assert!(publish.ends_with(data.as_bytes()));
        assert_eq!(usize::from(publish[0]), publish.len() - 1);
    }
}
