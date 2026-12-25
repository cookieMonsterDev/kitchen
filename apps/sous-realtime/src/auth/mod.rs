//! Checks the tokens (JWT) with which clients connect and subscribe.

mod claims;
mod jwks;
mod keys;
#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;
mod token;

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

use crate::{
    access::{Admission, Grant},
    config::{KeySource, TokenRules, TokenSettings},
};

use claims::Validity;
use jwks::RemoteKeys;
pub use keys::Key;
use token::UncheckedToken;

pub struct Auth {
    connections: Checker,
    /// `None` when tokens for subscriptions are checked like those for connections.
    subscriptions: Option<Checker>,
}

/// What a token for a subscription says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionToken {
    /// The user for whom it was made.
    pub user: String,
    pub channel: String,
    pub grant: Grant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// It is not valid now, and the client can come back with a new one. The signature was good, or
    /// its key may not be published yet.
    #[error("the token is expired")]
    Expired,
    #[error("the token is invalid")]
    Invalid,
    /// The keys to check it could not be loaded, so it may be valid.
    #[error("the token cannot be checked now")]
    Unavailable,
}

impl Auth {
    /// Call it in a runtime that lives as long as the node. With a JWKS, a task there loads the
    /// keys for all shards.
    pub fn new(settings: TokenSettings) -> anyhow::Result<Self> {
        Ok(Self {
            connections: Checker::new(settings.connections)?,
            subscriptions: settings.subscriptions.map(Checker::new).transpose()?,
        })
    }

    /// Checks a token with which a client connects or refreshes its connection. The credentials can
    /// be over already when the token has a separate `expire_at`.
    pub async fn admission(&self, token: &str) -> Result<Admission, TokenError> {
        let (claims, expire_at) = self.connections.check(token).await?;
        claims::admission(&claims, expire_at)
    }

    /// Checks a token with which a client subscribes or refreshes its subscription. The caller
    /// compares the user and the channel. The grant can be over already when the token has a
    /// separate `expire_at`.
    pub async fn subscription(&self, token: &str) -> Result<SubscriptionToken, TokenError> {
        let checker = self.subscriptions.as_ref().unwrap_or(&self.connections);
        let (claims, expire_at) = checker.check(token).await?;
        claims::subscription(&claims, expire_at)
    }
}

struct Checker {
    keys: Keys,
    audience: Option<String>,
    issuer: Option<String>,
}

enum Keys {
    Fixed(Vec<Key>),
    Remote(RemoteKeys),
}

impl Checker {
    fn new(rules: TokenRules) -> anyhow::Result<Self> {
        let keys = match rules.keys {
            KeySource::Fixed(keys) => Keys::Fixed(keys),
            KeySource::Jwks(url) => Keys::Remote(RemoteKeys::new(url)?),
        };
        Ok(Self {
            keys,
            audience: rules.audience,
            issuer: rules.issuer,
        })
    }

    /// Returns the claims, and the time at which the connection or the subscription ends.
    async fn check(&self, token: &str) -> Result<(Vec<u8>, Option<u64>), TokenError> {
        let token = UncheckedToken::parse(token).ok_or(TokenError::Invalid)?;
        let claims = match &self.keys {
            Keys::Fixed(keys) => token.verify(keys),
            Keys::Remote(keys) => {
                let id = token.key_id().ok_or(TokenError::Invalid)?;
                token.verify(&keys.find(id).await?)
            }
        };
        let claims = claims.ok_or(TokenError::Invalid)?;
        let validity: Validity = claims::read(&claims)?;
        let expire_at = validity.check(self.audience.as_deref(), self.issuer.as_deref())?;
        Ok((claims, expire_at))
    }
}

/// Reads base64 as tokens and JSON Web Keys have it.
fn decode(text: &str) -> Option<Vec<u8>> {
    BASE64_URL_SAFE_NO_PAD.decode(text).ok()
}
