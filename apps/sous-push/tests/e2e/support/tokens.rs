//! The tokens with which an app talks to the server. Its backend signs them.

use aws_lc_rs::{
    hmac::{HMAC_SHA256, Key, sign},
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use jiff::Timestamp;
use rcgen::KeyPair;
use serde_json::{Value, json};

use super::with;

pub const CLIENT_SECRET: &str = "e2e-client-secret-of-the-app-shop";

/// A token of the app `shop` for a user. `changes` are of the claims, and `null` takes one away.
pub fn client_token(user: &str, changes: Value) -> String {
    let key = Key::new(HMAC_SHA256, CLIENT_SECRET.as_bytes());
    token("HS256", user, changes, |text| {
        sign(&key, text).as_ref().to_vec()
    })
}

pub fn es256_client_token(user: &str, key: &KeyPair) -> String {
    let key =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &key.serialize_der()).unwrap();
    token("ES256", user, json!({}), |text| {
        key.sign(&SystemRandom::new(), text)
            .unwrap()
            .as_ref()
            .to_vec()
    })
}

fn token(
    algorithm: &str,
    user: &str,
    changes: Value,
    signature: impl Fn(&[u8]) -> Vec<u8>,
) -> String {
    let now = Timestamp::now().as_second();
    let claims = json!({ "aud": "sous-push/shop", "sub": user, "iat": now, "exp": now + 3600 });
    let header = json!({ "typ": "JWT", "alg": algorithm });
    let parts = [header, with(claims, changes)];
    let parts = parts.map(|part| BASE64_URL_SAFE_NO_PAD.encode(part.to_string()));
    let text = parts.join(".");
    let signature = BASE64_URL_SAFE_NO_PAD.encode(signature(text.as_bytes()));
    format!("{text}.{signature}")
}
