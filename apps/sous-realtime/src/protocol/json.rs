//! JSON messages: one on each line, with payloads as raw JSON.

use std::{io, str};

use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::ser::Formatter;

use super::{Command, DecodeError, NotJson, Reply, SubscribeEntry};

pub fn take_command(message: &mut &[u8]) -> Result<Command, DecodeError> {
    let text = without_blank_start(message);
    let end = text.iter().position(|byte| *byte == b'\n');
    let (line, rest) = text.split_at(end.unwrap_or(text.len()));
    *message = without_blank_start(rest);
    read_command(line)
}

fn without_blank_start(text: &[u8]) -> &[u8] {
    let is_blank = |byte: &u8| b" \t\r\n".contains(byte);
    let start = text.iter().position(|byte| !is_blank(byte));
    &text[start.unwrap_or(text.len())..]
}

fn read_command(line: &[u8]) -> Result<Command, DecodeError> {
    // Serde does not check the encoding of the fields that it skips.
    let line = str::from_utf8(line).map_err(|_| DecodeError)?;
    // It would also take a list of the values of the fields.
    if !line.trim_start().starts_with('{') {
        return Err(DecodeError);
    }
    serde_json::from_str(line).map_err(|_| DecodeError)
}

pub fn write_reply(reply: &Reply, output: &mut Vec<u8>) -> Result<(), NotJson> {
    let start = output.len();
    let mut serializer = serde_json::Serializer::with_formatter(&mut *output, OneLine);
    reply.serialize(&mut serializer).map_err(|_| {
        output.truncate(start);
        NotJson
    })
}

/// Writes compact JSON, and payloads without their line breaks. JSON allows a line break only
/// between tokens, and a client would take it for the end of the message. Server-Sent Events also
/// have a carriage return for that.
struct OneLine;

impl Formatter for OneLine {
    fn write_raw_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        fragment
            .as_bytes()
            .split(|byte| matches!(byte, b'\n' | b'\r'))
            .try_for_each(|part| writer.write_all(part))
    }
}

/// Reads the bytes of a string.
pub fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Bytes, D::Error> {
    String::deserialize(deserializer).map(Bytes::from)
}

/// Writes the entries as one object.
pub fn map<S: Serializer>(entries: &[SubscribeEntry], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_map(entries.iter().map(|entry| (&entry.channel, &entry.result)))
}

/// Reads and writes a payload as it is, instead of as a list of numbers.
///
/// `null` is a payload like any other. Only a missing one is empty.
pub mod raw {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::Error};
    use serde_json::value::RawValue;

    pub fn serialize<S: Serializer>(payload: &Bytes, serializer: S) -> Result<S::Ok, S::Error> {
        let payload: &RawValue = serde_json::from_slice(payload).map_err(S::Error::custom)?;
        payload.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Bytes, D::Error> {
        let payload = <&RawValue>::deserialize(deserializer)?;
        Ok(Bytes::copy_from_slice(payload.get().as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        super::{
            ConnectRequest, Empty, Encoding, HistoryRequest, PublishRequest, RpcResult,
            StreamPosition, SubscribeRequest, tests::read_all,
        },
        *,
    };

    fn read(frame: impl AsRef<[u8]>) -> Vec<Option<Command>> {
        read_all(Encoding::Json, frame.as_ref())
    }

    fn read_one(line: &str) -> Command {
        read_command(line.as_bytes()).unwrap_or_else(|_| panic!("{line} is a command"))
    }

    fn subscribe(id: u32, channel: &str) -> Command {
        Command {
            id,
            subscribe: Some(SubscribeRequest {
                channel: channel.to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn write(payload: &'static str) -> Option<String> {
        let reply = Reply {
            rpc: Some(RpcResult {
                data: Bytes::from_static(payload.as_bytes()),
            }),
            ..Default::default()
        };
        let mut output = Vec::new();
        write_reply(&reply, &mut output).ok()?;
        Some(String::from_utf8(output).unwrap())
    }

    #[test]
    fn reads_the_commands_of_a_frame() {
        let frame = r#"{"id": 1, "subscribe": {"channel": "ch1"}}
{"id": 2, "subscribe": {"channel": "ch2"}}"#;
        let expected = [Some(subscribe(1, "ch1")), Some(subscribe(2, "ch2"))];
        assert_eq!(read(frame), expected);

        let with_blank_lines = format!("\n \t\r\n {}\r\n\n", frame.replace('\n', " \r\n\r\n\t"));
        assert_eq!(read(with_blank_lines), expected);
    }

    #[test]
    fn reads_every_kind_of_value() {
        let line = r#"{"connect":{"token":"t\u00e9\n","data":{"a": [1, null]},"name":"js","version":"1","headers":{"x":"1","y":"2"},"subs":{"a":{"recover":true,"offset":18446744073709551615,"epoch":"e"},"b":{}}},"id":4294967295}"#;
        let connect = ConnectRequest {
            token: "té\n".to_owned(),
            data: Bytes::from_static(br#"{"a": [1, null]}"#),
            subs: BTreeMap::from([
                (
                    "a".to_owned(),
                    SubscribeRequest {
                        recover: true,
                        offset: u64::MAX,
                        epoch: "e".to_owned(),
                        ..Default::default()
                    },
                ),
                ("b".to_owned(), SubscribeRequest::default()),
            ]),
            name: "js".to_owned(),
            version: "1".to_owned(),
            headers: BTreeMap::from([
                ("x".to_owned(), "1".to_owned()),
                ("y".to_owned(), "2".to_owned()),
            ]),
        };
        let expected = Command {
            id: u32::MAX,
            connect: Some(connect),
            ..Default::default()
        };
        assert_eq!(read_one(line), expected);

        let line = r#"{"id":1,"history":{"channel":"a","limit":-1,"since":{"offset":3,"epoch":"e"},"reverse":true}}"#;
        let history = HistoryRequest {
            channel: "a".to_owned(),
            limit: -1,
            since: Some(StreamPosition {
                offset: 3,
                epoch: "e".to_owned(),
            }),
            reverse: true,
        };
        assert_eq!(read_one(line).history, Some(history));
    }

    #[test]
    fn an_empty_command_is_a_pong() {
        assert_eq!(read("{}"), [Some(Command::default())]);
        assert_eq!(read_one(r#"{"ping":{}}"#).ping, Some(Empty {}));
    }

    #[test]
    fn skips_unknown_fields() {
        let line = r#"{"id":1,"new":[{"id":2}],"subscribe":{"channel":"a","delta":"fossil"}}"#;
        assert_eq!(read_one(line), subscribe(1, "a"));
        // Names are case-sensitive.
        assert_eq!(read_one(r#"{"ID":1,"Connect":{}}"#), Command::default());
    }

    #[test]
    fn a_null_message_is_not_set() {
        assert_eq!(read_one(r#"{"connect":null}"#), Command::default());
    }

    #[test]
    fn a_frame_without_a_command_is_an_error() {
        for frame in ["", "\n", " \r\n\t\n"] {
            assert_eq!(read(frame), [None], "{frame:?}");
        }
    }

    #[test]
    fn refuses_invalid_commands() {
        for line in [
            "{",
            "null",
            "1",
            "[]",
            "[1]",
            r#"{"id":1,"connect":""}"#,
            r#"{"id":-1}"#,
            r#"{"id":4294967296}"#,
            r#"{"id":1.5}"#,
            r#"{"id":01}"#,
            r#"{"id":"1"}"#,
            r#"{"id":null}"#,
            r#"{"id":1,}"#,
            "{'id':1}",
            "{id:1}",
            r#"{"id":1}//"#,
            r#"{"id":NaN}"#,
            r#"{"id":1,"connect":{"token":"\ud800"}}"#,
            "{\"id\":1,\"connect\":{\"token\":\"\t\"}}",
            "\u{c}{}",
            "\u{feff}{}",
            // More than one command on a line.
            "{}{}",
            r#"{"id":1} {"id":2}"#,
            r#"{"id":1},"#,
            // Repeated keys.
            r#"{"id":1,"id":1}"#,
            r#"{"ping":null,"ping":{}}"#,
            r#"{"id":1,"\u0069d":1}"#,
            r#"{"id":1,"publish":{"data":1,"data":2}}"#,
            r#"{"id":1,"connect":{"subs":{"a":{"epoch":"","epoch":""}}}}"#,
        ] {
            assert_eq!(read(line), [None], "{line}");
        }
    }

    #[test]
    fn refuses_invalid_utf8_everywhere() {
        for line in [
            b"{\"id\":1,\"connect\":{\"token\":\"\xff\"}}".as_slice(),
            b"{\"id\":1,\"publish\":{\"data\":\"\xff\"}}",
            b"{\"id\":1,\"new\":\"\xff\"}",
            b"{\"id\":1,\"\xff\":1}",
        ] {
            assert_eq!(read(line), [None]);
        }
    }

    #[test]
    fn ends_after_an_error() {
        let frame = b"{\"id\":1}\n{\"id\":}\n{\"id\":3}";
        let expected = [
            Some(Command {
                id: 1,
                ..Default::default()
            }),
            None,
        ];
        assert_eq!(read(frame), expected);
        assert_eq!(read(b"{\"id\":1}\n\xff\n{\"id\":3}"), expected);
    }

    #[test]
    fn reads_payloads_as_they_are() {
        for (publish, data) in [
            (
                r#"{"data": {"b": 1.0,  "a":"\u00e9"} }"#,
                r#"{"b": 1.0,  "a":"\u00e9"}"#,
            ),
            (r#"{"data":"text"}"#, r#""text""#),
            (r#"{"data":null}"#, "null"),
            ("{}", ""),
        ] {
            let command = read_one(&format!(r#"{{"publish":{publish}}}"#));
            let expected = PublishRequest {
                data: Bytes::from(data),
                ..Default::default()
            };
            assert_eq!(command.publish, Some(expected));
        }
    }

    #[test]
    fn writes_payloads_on_one_line() {
        for (payload, data) in [
            (r#"{"a": "\n"}"#, r#"{"a": "\n"}"#),
            ("\n{\n\"a\":\r\n [1,\n\r2]\n}\n", "{\"a\": [1,2]}"),
            ("null", "null"),
            ("1e999", "1e999"),
        ] {
            let expected = format!(r#"{{"rpc":{{"data":{data}}}}}"#);
            assert_eq!(write(payload), Some(expected));
        }
    }

    #[test]
    fn refuses_a_payload_that_is_not_json() {
        for payload in ["{", "a", "{}{}", "{},\"id\":2", "\"\n\"", " \n", "1\n2"] {
            assert_eq!(write(payload), None, "{payload:?}");
        }
    }

    #[test]
    fn leaves_the_output_as_it_was_after_an_error() {
        let result = |data| RpcResult { data };
        let mut output = b"{}\n".to_vec();
        for data in [&b"{"[..], b"\"\xff\"", b"[\"\xff\"]"] {
            let reply = Reply {
                id: 1,
                rpc: Some(result(Bytes::from_static(data))),
                ..Default::default()
            };
            assert!(write_reply(&reply, &mut output).is_err());
            assert_eq!(output, b"{}\n");
        }
        let reply = Reply {
            id: 1,
            rpc: Some(result(Bytes::new())),
            ..Default::default()
        };
        write_reply(&reply, &mut output).unwrap();
        assert_eq!(output, b"{}\n{\"id\":1,\"rpc\":{}}");
    }
}
