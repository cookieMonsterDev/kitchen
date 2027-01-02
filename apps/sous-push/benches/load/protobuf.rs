//! The few parts of Protobuf that a request to Gorush needs. The numbers of the fields are from
//! `rpc/proto/gorush.proto` of its version 1.23.0.

const VARINT: u64 = 0;
const LENGTH_DELIMITED: u64 = 2;

/// What the generator sends to one or more tokens.
pub struct Notification<'a> {
    pub tokens: &'a [String],
    pub platform: u64,
    pub title: &'a str,
    pub message: &'a str,
    pub topic: &'a str,
    pub push_type: &'a str,
    /// One entry of the data.
    pub data: (&'a str, &'a str),
}

impl Notification<'_> {
    /// The body of a call: whether it is compressed, its length, and the message.
    pub fn to_grpc(&self) -> Vec<u8> {
        const HIGH_PRIORITY: u64 = 1;
        let mut message = Vec::with_capacity(self.tokens.len() * 200 + 1000);
        for token in self.tokens {
            put_text(&mut message, 1, token);
        }
        put_number(&mut message, 2, self.platform);
        put_text(&mut message, 3, self.message);
        put_text(&mut message, 4, self.title);
        put_text(&mut message, 5, self.topic);
        // A `google.protobuf.Struct` with one entry in its map, whose value is a text.
        let (name, value) = self.data;
        let (mut text, mut entry, mut data) = (Vec::new(), Vec::new(), Vec::new());
        put_text(&mut text, 3, value);
        put_text(&mut entry, 1, name);
        put_bytes(&mut entry, 2, &text);
        put_bytes(&mut data, 1, &entry);
        put_bytes(&mut message, 14, &data);
        put_number(&mut message, 16, HIGH_PRIORITY);
        put_text(&mut message, 18, self.push_type);

        let mut body = vec![0];
        body.extend((message.len() as u32).to_be_bytes());
        body.extend(message);
        body
    }
}

fn put_number(message: &mut Vec<u8>, field: u64, value: u64) {
    put_varint(message, field << 3 | VARINT);
    put_varint(message, value);
}

/// An empty text is the default, which is left out.
fn put_text(message: &mut Vec<u8>, field: u64, text: &str) {
    if !text.is_empty() {
        put_bytes(message, field, text.as_bytes());
    }
}

fn put_bytes(message: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    put_varint(message, field << 3 | LENGTH_DELIMITED);
    put_varint(message, bytes.len() as u64);
    message.extend(bytes);
}

fn put_varint(message: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        message.push(value as u8 | 0x80);
        value >>= 7;
    }
    message.push(value as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_have_seven_bits_in_each_byte() {
        let mut message = Vec::new();
        put_number(&mut message, 16, 300);
        assert_eq!(message, [0x80, 0x01, 0xac, 0x02]);
    }

    #[test]
    fn a_call_has_the_length_of_its_message() {
        let notification = Notification {
            tokens: &["a".to_owned(), "b".to_owned()],
            platform: 2,
            title: "t",
            message: "m",
            topic: "",
            push_type: "",
            data: ("k", "v"),
        };
        #[rustfmt::skip]
        let message = [
            0x0a, 1, b'a', 0x0a, 1, b'b', 0x10, 2, 0x1a, 1, b'm', 0x22, 1, b't',
            0x72, 10, 0x0a, 8, 0x0a, 1, b'k', 0x12, 3, 0x1a, 1, b'v',
            0x80, 0x01, 1,
        ];
        let body = notification.to_grpc();
        assert_eq!(body[..5], [0, 0, 0, 0, message.len() as u8]);
        assert_eq!(body[5..], message);
    }
}
