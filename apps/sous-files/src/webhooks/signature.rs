//! Symmetric signatures of the Standard Webhooks specification.

use base64::{Engine, prelude::BASE64_STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// The `webhook-signature` header: one signature for each key.
pub fn sign(keys: &[Vec<u8>], event_id: &str, timestamp: i64, body: &str) -> String {
    let content = format!("{event_id}.{timestamp}.{body}");
    let signatures: Vec<_> = keys
        .iter()
        .map(|key| {
            let mut hmac =
                Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
            hmac.update(content.as_bytes());
            let signature = BASE64_STANDARD.encode(hmac.finalize().into_bytes());
            format!("v1,{signature}")
        })
        .collect();
    signatures.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vector that the reference libraries test with.
    const KEY: &str = "C2FVsBQIhrscChlQIMV+b5sSYspob7oD";
    const EVENT_ID: &str = "msg_27UH4WbU6Z5A5EzD8u03UvzRbpk";
    const TIMESTAMP: i64 = 1649367553;
    const BODY: &str = r#"{"email":"test@example.com","username":"test_user"}"#;
    const SIGNATURE: &str = "v1,tZ1I4/hDygAJgO5TYxiSd6Sd0kDW6hPenDe+bTa3Kkw=";

    #[test]
    fn matches_the_reference_libraries() {
        let keys = [BASE64_STANDARD.decode(KEY).unwrap()];
        assert_eq!(sign(&keys, EVENT_ID, TIMESTAMP, BODY), SIGNATURE);
    }

    #[test]
    fn signs_with_every_key_during_a_rotation() {
        let new_key = vec![7; 32];
        let keys = [new_key.clone(), BASE64_STANDARD.decode(KEY).unwrap()];
        let new_signature = sign(&[new_key], EVENT_ID, TIMESTAMP, BODY);
        assert_eq!(
            sign(&keys, EVENT_ID, TIMESTAMP, BODY),
            format!("{new_signature} {SIGNATURE}")
        );
    }
}
