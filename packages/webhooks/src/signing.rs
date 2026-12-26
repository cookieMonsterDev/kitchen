use std::ops::RangeInclusive;

use aws_lc_rs::hmac;
use base64::{Engine, prelude::BASE64_STANDARD};

/// Standard Webhooks asks for keys of 24 to 64 bytes.
const KEY_BYTES: RangeInclusive<usize> = 24..=64;

/// The keys that sign each webhook. The first is current. The others are for receivers that have not
/// switched to it yet.
#[derive(Clone)]
pub struct SigningKeys(Vec<hmac::Key>);

impl SigningKeys {
    /// Reads secrets such as `whsec_<base64>`, with whitespace in between. Returns `None` when there
    /// is none, or when one of them is invalid.
    pub fn parse(secrets: &str) -> Option<Self> {
        let keys: Vec<_> = secrets
            .split_whitespace()
            .map(parse_key)
            .collect::<Option<_>>()?;
        (!keys.is_empty()).then_some(Self(keys))
    }

    /// The value of `webhook-signature`: one signature for each key, in their order. `timestamp` is in
    /// Unix seconds.
    pub fn sign(&self, id: &str, timestamp: i64, body: &[u8]) -> String {
        let prefix = format!("{id}.{timestamp}.");
        let mut signatures = String::new();
        for key in &self.0 {
            // In two parts, because joining them would copy the body.
            let mut context = hmac::Context::with_key(key);
            context.update(prefix.as_bytes());
            context.update(body);
            if !signatures.is_empty() {
                signatures.push(' ');
            }
            signatures.push_str("v1,");
            BASE64_STANDARD.encode_string(context.sign(), &mut signatures);
        }
        signatures
    }
}

fn parse_key(secret: &str) -> Option<hmac::Key> {
    let key = BASE64_STANDARD
        .decode(secret.strip_prefix("whsec_")?)
        .ok()?;
    KEY_BYTES
        .contains(&key.len())
        .then(|| hmac::Key::new(hmac::HMAC_SHA256, &key))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Example {
        secret: &'static str,
        id: &'static str,
        timestamp: i64,
        body: &'static str,
        signature: &'static str,
    }

    /// Those with which the reference libraries are tested.
    const EXAMPLES: [Example; 2] = [
        Example {
            secret: "whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD",
            id: "msg_27UH4WbU6Z5A5EzD8u03UvzRbpk",
            timestamp: 1_649_367_553,
            body: r#"{"email":"test@example.com","username":"test_user"}"#,
            signature: "v1,tZ1I4/hDygAJgO5TYxiSd6Sd0kDW6hPenDe+bTa3Kkw=",
        },
        Example {
            secret: "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
            id: "msg_p5jXN8AQM9LWM0D4loKWxJek",
            timestamp: 1_614_265_330,
            body: r#"{"test": 2432232314}"#,
            signature: "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=",
        },
    ];

    fn sign(secrets: &str, example: &Example) -> String {
        let keys = SigningKeys::parse(secrets).unwrap();
        keys.sign(example.id, example.timestamp, example.body.as_bytes())
    }

    fn secret_of(bytes: usize) -> String {
        format!("whsec_{}", BASE64_STANDARD.encode(vec![7; bytes]))
    }

    #[test]
    fn matches_the_reference_libraries() {
        for example in &EXAMPLES {
            assert_eq!(sign(example.secret, example), example.signature);
        }
    }

    #[test]
    fn signs_with_every_key_in_their_order() {
        let new = secret_of(32);
        for example in &EXAMPLES {
            let (old, old_signature) = (example.secret, example.signature);
            let new_signature = sign(&new, example);
            assert_eq!(
                sign(&format!("{new} {old}"), example),
                format!("{new_signature} {old_signature}")
            );
            assert_eq!(
                sign(&format!("{old}\n{new}\n"), example),
                format!("{old_signature} {new_signature}")
            );
        }
    }

    #[test]
    fn takes_only_keys_of_24_to_64_bytes() {
        for bytes in [24, 64] {
            assert!(SigningKeys::parse(&secret_of(bytes)).is_some(), "{bytes}");
        }
        let valid = secret_of(32);
        let without_prefix = valid.strip_prefix("whsec_").unwrap();
        let without_padding = valid.trim_end_matches('=');
        for (name, secret) in [
            ("23 bytes", secret_of(23).as_str()),
            ("65 bytes", &secret_of(65)),
            ("without the prefix", without_prefix),
            ("without the padding", without_padding),
            ("only the prefix", "whsec_"),
            ("not a secret", "hunter2"),
        ] {
            assert!(SigningKeys::parse(secret).is_none(), "{name}");
            let secrets = format!("{valid} {secret}");
            assert!(
                SigningKeys::parse(&secrets).is_none(),
                "{name}, after a valid one"
            );
        }
        assert!(SigningKeys::parse(" \n").is_none());
    }
}
