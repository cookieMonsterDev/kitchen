//! Protobuf messages, each with its length in front of it.

use prost::Message;

use super::{Command, DecodeError, Reply};

pub fn take_command(message: &mut &[u8]) -> Result<Command, DecodeError> {
    Command::decode_length_delimited(message).map_err(|_| DecodeError)
}

pub fn write_reply(reply: &Reply, output: &mut Vec<u8>) {
    reply
        .encode_length_delimited(output)
        .expect("a vector has room for any message");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bytes::Bytes;

    use super::{
        super::{
            ChannelRequest, ConnectRequest, ConnectResult, Empty, Encoding, HistoryRequest,
            PublishRequest, RefreshRequest, RpcRequest, StreamPosition, SubRefreshRequest,
            SubscribeEntry, SubscribeRequest, SubscribeResult, tests::read_all,
        },
        *,
    };

    fn read(frame: &[u8]) -> Vec<Option<Command>> {
        read_all(Encoding::Protobuf, frame)
    }

    /// A field with a number below 16 and a value below 128.
    fn number(field: u8, value: u8) -> Vec<u8> {
        vec![field << 3, value]
    }

    /// A field with a number below 16 that holds a string, bytes or a message.
    fn bytes(field: u8, value: impl AsRef<[u8]>) -> Vec<u8> {
        [&[field << 3 | 2], delimited(value).as_slice()].concat()
    }

    fn delimited(value: impl AsRef<[u8]>) -> Vec<u8> {
        let value = value.as_ref();
        let len = u8::try_from(value.len()).unwrap();
        assert!(len < 128, "the length must fit in one byte");
        [&[len], value].concat()
    }

    /// The numbers here are those of the schema, so that a wrong one in the types is noticed.
    #[test]
    fn reads_every_field_of_a_command() {
        let text = str::to_owned;
        let payload = || Bytes::from_static(b"\0\xff");
        let subscribe = SubscribeRequest {
            channel: text("c"),
            token: text("t"),
            recover: true,
            epoch: text("e"),
            offset: 5,
            data: payload(),
            join_leave: true,
            tags_filter: Some(Empty {}),
            flag: 2,
            kind: 1,
        };
        let subscribe_bytes = [
            bytes(1, "c"),
            bytes(2, "t"),
            number(3, 1),
            bytes(6, "e"),
            number(7, 5),
            bytes(8, payload()),
            // These two are wishes that nothing here needs.
            number(9, 1),
            number(10, 1),
            number(11, 1),
            bytes(13, bytes(1, "eq")),
            number(14, 2),
            number(15, 1),
        ]
        .concat();
        let connect = ConnectRequest {
            token: text("t"),
            data: payload(),
            subs: BTreeMap::from([(text("c"), subscribe.clone())]),
            name: text("n"),
            version: text("v"),
            headers: BTreeMap::from([(text("k"), text("v"))]),
        };
        let connect_bytes = [
            bytes(1, "t"),
            bytes(2, payload()),
            bytes(3, [bytes(1, "c"), bytes(2, &subscribe_bytes)].concat()),
            bytes(4, "n"),
            bytes(5, "v"),
            bytes(6, [bytes(1, "k"), bytes(2, "v")].concat()),
        ]
        .concat();
        let channel = ChannelRequest { channel: text("c") };
        let publish = PublishRequest {
            channel: text("c"),
            data: payload(),
            kind: 1,
        };
        let history = HistoryRequest {
            channel: text("c"),
            limit: 9,
            since: Some(StreamPosition {
                offset: 5,
                epoch: text("e"),
            }),
            reverse: true,
        };
        let history_bytes = [
            bytes(1, "c"),
            number(7, 9),
            bytes(8, [number(1, 5), bytes(2, "e")].concat()),
            number(9, 1),
        ]
        .concat();
        let sub_refresh = SubRefreshRequest {
            channel: text("c"),
            token: text("t"),
        };
        let rpc = RpcRequest {
            data: payload(),
            method: text("m"),
        };

        #[rustfmt::skip]
        let expected = [
            (bytes(4, connect_bytes), Command { connect: Some(connect), ..Default::default() }),
            (bytes(5, subscribe_bytes), Command { subscribe: Some(subscribe), ..Default::default() }),
            (bytes(6, bytes(1, "c")), Command { unsubscribe: Some(channel.clone()), ..Default::default() }),
            (
                bytes(7, [bytes(1, "c"), bytes(2, payload()), number(3, 1)].concat()),
                Command { publish: Some(publish), ..Default::default() },
            ),
            (bytes(8, bytes(1, "c")), Command { presence: Some(channel.clone()), ..Default::default() }),
            (bytes(9, bytes(1, "c")), Command { presence_stats: Some(channel), ..Default::default() }),
            (bytes(10, history_bytes), Command { history: Some(history), ..Default::default() }),
            (bytes(11, ""), Command { ping: Some(Empty {}), ..Default::default() }),
            (
                bytes(12, bytes(1, payload())),
                Command { send: Some(Empty {}), ..Default::default() },
            ),
            (
                bytes(13, [bytes(1, payload()), bytes(2, "m")].concat()),
                Command { rpc: Some(rpc), ..Default::default() },
            ),
            (
                bytes(14, bytes(1, "t")),
                Command { refresh: Some(RefreshRequest { token: text("t") }), ..Default::default() },
            ),
            (
                bytes(15, [bytes(1, "c"), bytes(2, "t"), number(3, 1)].concat()),
                Command { sub_refresh: Some(sub_refresh), ..Default::default() },
            ),
        ];
        for (request, command) in expected {
            let frame = delimited([number(1, 7), request].concat());
            assert_eq!(read(&frame), [Some(Command { id: 7, ..command })]);
        }
    }

    #[test]
    fn reads_the_commands_of_a_frame() {
        let with_id = |id| Command {
            id,
            ..Default::default()
        };
        // The second is a pong, and the third has a length and an ID of two bytes, and a field
        // that is not known.
        let long = [&[8, 0xAC, 2][..], &[0x82, 2, 125], &[0; 125]].concat();
        let frame = [&[2, 8, 1, 0][..], &[0x83, 1], &long].concat();
        assert_eq!(long.len(), 0x83);
        assert_eq!(
            read(&frame),
            [Some(with_id(1)), Some(with_id(0)), Some(with_id(300))]
        );
    }

    #[test]
    fn an_empty_message_is_a_ping_or_a_pong() {
        assert_eq!(read(&[0]), [Some(Command::default())]);
        let mut output = Vec::new();
        write_reply(&Reply::default(), &mut output);
        assert_eq!(output, [0]);
    }

    #[test]
    fn a_channel_about_which_there_is_nothing_to_say_has_an_empty_result() {
        let entry = SubscribeEntry {
            channel: "c".to_owned(),
            result: SubscribeResult::default(),
        };
        let connect = ConnectResult {
            subs: vec![entry],
            ..Default::default()
        };
        let reply = Reply {
            connect: Some(connect),
            ..Default::default()
        };
        let mut output = Vec::new();
        write_reply(&reply, &mut output);
        let entry = [bytes(1, "c"), bytes(2, "")].concat();
        assert_eq!(output, delimited(bytes(5, bytes(6, entry))));
    }

    #[test]
    fn a_frame_without_a_command_is_an_error() {
        assert_eq!(read(&[]), [None]);
    }

    #[test]
    fn refuses_a_frame_that_is_cut() {
        let publish = [bytes(1, "channel"), bytes(2, r#"{"a":1}"#)].concat();
        let message = [vec![8, 0xAC, 2], bytes(7, publish)].concat();
        let frame = delimited(&message);
        assert!(read(&frame)[0].is_some());
        for len in 0..frame.len() {
            assert_eq!(read(&frame[..len]), [None], "{len} bytes");
        }
        // A cut message whose length was corrected. Between two fields it is complete.
        for len in (0..message.len()).filter(|len| ![0, 3].contains(len)) {
            assert_eq!(read(&delimited(&message[..len])), [None], "{len} bytes");
        }
    }

    #[test]
    fn refuses_invalid_commands() {
        for (message, reason) in [
            (vec![0x0A, 1, b'a'], "an ID that is a string"),
            (vec![0], "a field with the number zero"),
            (vec![0x0F], "a wire type that does not exist"),
            (bytes(7, bytes(1, b"\xff")), "a string that is not UTF-8"),
            (
                bytes(4, bytes(6, bytes(1, b"\xff"))),
                "a key that is not UTF-8",
            ),
            (bytes(7, [0x0A, 9, b'a']), "a string that is too long"),
            (
                [bytes(7, [0x0A, 2, b'a']), number(1, 1)].concat(),
                "a string that ends after its message",
            ),
        ] {
            assert_eq!(read(&delimited(message)), [None], "{reason}");
        }
        assert_eq!(read(&[0xff; 11]), [None], "a length without an end");
        let largest_len = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1];
        assert_eq!(read(&largest_len), [None], "the largest length");
    }

    #[test]
    fn ends_after_an_error() {
        let commands = read(&[2, 8, 1, 1, 8, 2, 8, 3]);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].as_ref().unwrap().id, 1);
        assert_eq!(commands[1], None);
    }
}
