//! What the signatures of all providers are made of.

use std::borrow::Cow;

use hmac::{Hmac, KeyInit, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha2::Sha256;

pub fn hmac_sha256(key: &[u8], text: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts every key length");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().into()
}

/// Everything but the characters that the schemes leave as they are.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

const ENCODED_IN_PATHS: &AsciiSet = &ENCODED.remove(b'/');

pub fn encode(text: &str) -> Cow<'_, str> {
    utf8_percent_encode(text, ENCODED).into()
}

pub fn encode_path(path: &str) -> String {
    utf8_percent_encode(path, ENCODED_IN_PATHS).to_string()
}
