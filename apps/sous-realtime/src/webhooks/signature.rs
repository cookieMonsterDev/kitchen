//! Signatures with a common secret, as Standard Webhooks describes them.

use aws_lc_rs::hmac;
use base64::{Engine, prelude::BASE64_STANDARD};

/// The value of `webhook-signature`: one signature for each key. `timestamp` is in Unix seconds.
pub fn sign(keys: &[hmac::Key], id: &str, timestamp: u64, body: &[u8]) -> String {
    let content = [format!("{id}.{timestamp}.").as_bytes(), body].concat();
    let signatures = keys.iter().map(|key| {
        let signature = hmac::sign(key, &content);
        format!("v1,{}", BASE64_STANDARD.encode(signature))
    });
    signatures.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_that_of_the_reference_libraries() {
        // The example with which they are tested.
        let key = BASE64_STANDARD
            .decode("MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw")
            .unwrap();
        let old = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let new = hmac::Key::new(hmac::HMAC_SHA256, &[7; 32]);
        let (id, timestamp) = ("msg_p5jXN8AQM9LWM0D4loKWxJek", 1_614_265_330);
        let body = br#"{"test": 2432232314}"#;
        let expected = "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=";
        assert_eq!(
            sign(std::slice::from_ref(&old), id, timestamp, body),
            expected
        );
        let both = sign(&[new, old], id, timestamp, body);
        assert!(both.starts_with("v1,") && both.ends_with(&format!(" {expected}")));
    }
}
