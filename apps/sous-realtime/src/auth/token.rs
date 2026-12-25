//! Signed tokens in the compact form of JSON Web Signatures (RFC 7515).

use serde::{Deserialize, de::IgnoredAny};

use super::{decode, keys::Key};

/// A token whose signature is not checked yet.
pub struct UncheckedToken<'a> {
    header: Header,
    /// The header and the claims, as they were signed.
    signed: &'a str,
    claims: &'a str,
    signature: Vec<u8>,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
    /// Extensions that a reader must understand.
    crit: Option<IgnoredAny>,
}

impl<'a> UncheckedToken<'a> {
    /// Returns `None` for what is not a token.
    pub fn parse(text: &'a str) -> Option<Self> {
        let (signed, signature) = text.rsplit_once('.')?;
        let (header, claims) = signed.split_once('.')?;
        let header: Header = serde_json::from_slice(&decode(header)?).ok()?;
        // This server knows no extensions.
        if header.crit.is_some() {
            return None;
        }
        Some(Self {
            header,
            signed,
            claims,
            signature: decode(signature)?,
        })
    }

    /// The ID of the key with which the token says that it was signed.
    pub fn key_id(&self) -> Option<&str> {
        self.header.kid.as_deref()
    }

    /// Returns the claims, which are JSON, if one of the keys made the signature.
    pub fn verify(&self, keys: &[Key]) -> Option<Vec<u8>> {
        let is_genuine = keys
            .iter()
            .any(|key| key.verifies(&self.header.alg, self.signed.as_bytes(), &self.signature));
        is_genuine.then(|| decode(self.claims)).flatten()
    }
}
