use std::time::SystemTime;

use aws_lc_rs::hmac;
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde_json::{Value, json};

/// The key of all tokens in the tests.
pub const TOKEN_SECRET: &str = "e2e-token-secret-e2e-token-secret";

/// The code of the error for a token that is over already.
const TOKEN_EXPIRED: u64 = 109;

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

/// Starts something with tokens that end at the time that `start` gets, which is soon. `start`
/// returns the code of the error if the server refuses one. When a slow machine needed so long that
/// the end came first, it gets more time.
pub async fn start_what_ends_soon<T>(mut start: impl AsyncFnMut(i64) -> Result<T, u64>) -> T {
    let mut seconds = 1;
    loop {
        let end = seconds_from_now(seconds);
        match start(end).await {
            Ok(started) => return started,
            Err(TOKEN_EXPIRED) if end <= seconds_from_now(0) => seconds *= 2,
            Err(code) => panic!("refused {seconds} s before the end: {code}"),
        }
    }
}
