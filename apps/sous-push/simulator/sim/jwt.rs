//! Tokens that clients sign themselves.

use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
};

use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256, RSA_PSS_2048_8192_SHA256,
    UnparsedPublicKey, VerificationAlgorithm,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde_json::Value;

pub struct Jwt<'a> {
    pub header: Value,
    pub claims: Value,
    signed: &'a str,
    signature: Vec<u8>,
}

impl<'a> Jwt<'a> {
    pub fn read(token: &'a str) -> Option<Self> {
        let decode = |part: &str| BASE64_URL_SAFE_NO_PAD.decode(part).ok();
        let (signed, signature) = token.rsplit_once('.')?;
        let (header, claims) = signed.split_once('.')?;
        Some(Self {
            header: serde_json::from_slice(&decode(header)?).ok()?,
            claims: serde_json::from_slice(&decode(claims)?).ok()?,
            signed,
            signature: decode(signature)?,
        })
    }

    pub fn is_es256(&self, public_key: &[u8]) -> bool {
        self.is_signed("ES256", &ECDSA_P256_SHA256_FIXED, public_key)
    }

    pub fn is_rs256(&self, public_key: &[u8]) -> bool {
        self.is_signed("RS256", &RSA_PKCS1_2048_8192_SHA256, public_key)
    }

    pub fn is_ps256(&self, public_key: &[u8]) -> bool {
        self.is_signed("PS256", &RSA_PSS_2048_8192_SHA256, public_key)
    }

    fn is_signed(
        &self,
        name: &str,
        algorithm: &'static dyn VerificationAlgorithm,
        public_key: &[u8],
    ) -> bool {
        let key = UnparsedPublicKey::new(algorithm, public_key);
        self.header["alg"] == name && key.verify(self.signed.as_bytes(), &self.signature).is_ok()
    }

    /// A claim with a time, in seconds.
    pub fn time(&self, claim: &str) -> Option<i64> {
        self.claims[claim].as_i64()
    }
}

/// What was found out about tokens, because clients send the same one with many requests.
pub struct Checked<T>(RwLock<HashMap<String, T>>);

impl<T> Default for Checked<T> {
    fn default() -> Self {
        Self(RwLock::default())
    }
}

impl<T: Clone> Checked<T> {
    pub fn get(&self, token: &str, check: impl FnOnce() -> T) -> T {
        let known = self.0.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(result) = known.get(token) {
            return result.clone();
        }
        drop(known);
        let result = check();
        let mut known = self.0.write().unwrap_or_else(PoisonError::into_inner);
        known.insert(token.to_owned(), result.clone());
        result
    }
}
