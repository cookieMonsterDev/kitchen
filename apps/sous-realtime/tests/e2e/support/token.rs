use std::time::SystemTime;

use aws_lc_rs::hmac;
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde_json::{Value, json};

/// The key of all tokens in the tests.
pub const TOKEN_SECRET: &str = "e2e-token-secret-e2e-token-secret";

/// A token with these claims.
pub fn token(claims: &Value) -> String {
    let encode = |bytes: &[u8]| BASE64_URL_SAFE_NO_PAD.encode(bytes);
    let header = json!({ "alg": "HS256", "typ": "JWT" });
    let content = [header.to_string(), claims.to_string()].map(|part| encode(part.as_bytes()));
    let content = content.join(".");
    let key = hmac::Key::new(hmac::HMAC_SHA256, TOKEN_SECRET.as_bytes());
    let signature = hmac::sign(&key, content.as_bytes());
    format!("{content}.{}", encode(signature.as_ref()))
}

/// The Unix time after a number of seconds, of which the first may be over at any moment.
pub fn seconds_from_now(seconds: i64) -> i64 {
    let now = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
    i64::try_from(now).unwrap() + seconds
}
