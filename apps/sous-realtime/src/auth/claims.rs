//! What the claims of a token mean. They have the names and the meaning that Centrifugo gives them.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::value::RawValue;

use super::{SubscriptionToken, TokenError};
use crate::access::{self, Admission, Credentials, Grant};

/// The claims about the token itself.
#[derive(Deserialize)]
pub struct Validity {
    iss: Option<String>,
    aud: Option<Audience>,
    /// Some libraries write times with a fraction.
    exp: Option<f64>,
    nbf: Option<f64>,
    /// Replaces `exp` as the end of what the token allows. Zero means that there is no end.
    expire_at: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Several(Vec<String>),
}

impl Validity {
    /// Checks for whom and when the token is valid. Returns the time at which the connection or
    /// the subscription ends.
    ///
    /// A token that is not valid yet counts as expired, as in Centrifugo: the clock of the backend
    /// may be a little ahead. The client then comes back with a new token, while an invalid one
    /// would keep it away.
    pub fn check(
        &self,
        audience: Option<&str>,
        issuer: Option<&str>,
    ) -> Result<Option<u64>, TokenError> {
        let is_for = |audience: &str| match &self.aud {
            Some(Audience::One(name)) => name == audience,
            Some(Audience::Several(names)) => names.iter().any(|name| name == audience),
            None => false,
        };
        let is_for_us = audience.is_none_or(is_for);
        let is_from_issuer = issuer.is_none_or(|issuer| self.iss.as_deref() == Some(issuer));
        if !is_for_us || !is_from_issuer {
            return Err(TokenError::Invalid);
        }
        let now = access::unix_seconds();
        // Negative times become zero.
        let end = self.exp.map(|time| time as u64);
        let start = self.nbf.map(|time| time as u64);
        if end.is_some_and(|end| end <= now) || start.is_some_and(|start| start > now) {
            return Err(TokenError::Expired);
        }
        match self.expire_at {
            Some(_) => Ok(access::end(self.expire_at)),
            None => Ok(end),
        }
    }
}

/// The claims with which a client connects.
#[derive(Deserialize)]
struct ConnectionClaims {
    sub: Option<String>,
    info: Option<Box<RawValue>>,
    b64info: Option<String>,
    meta: Option<Box<RawValue>>,
    channels: Option<BTreeSet<String>>,
    subs: Option<BTreeMap<String, Option<Grant>>>,
    /// Only there in a token for a subscription.
    channel: Option<String>,
}

pub fn admission(claims: &[u8], expire_at: Option<u64>) -> Result<Admission, TokenError> {
    let claims: ConnectionClaims = read(claims)?;
    // A client gets tokens for subscriptions for less than a connection, so they must not open one.
    if claims.channel.is_some_and(|channel| !channel.is_empty()) {
        return Err(TokenError::Invalid);
    }
    // As in Centrifugo, `channels` only counts without `subs`.
    let subscriptions = match claims.subs.filter(|subs| !subs.is_empty()) {
        Some(subs) => subs
            .into_iter()
            .map(|(channel, grant)| (channel, grant.unwrap_or_default()))
            .collect(),
        None => claims
            .channels
            .unwrap_or_default()
            .into_iter()
            .map(|channel| (channel, Grant::default()))
            .collect(),
    };
    let info = access::payload(claims.info, claims.b64info).map_err(|_| TokenError::Invalid)?;
    let meta = access::payload(claims.meta, None).map_err(|_| TokenError::Invalid)?;
    Ok(Admission {
        credentials: Credentials {
            user: claims.sub.unwrap_or_default(),
            info,
            meta,
            expire_at,
        },
        subscriptions,
        ..Admission::default()
    })
}

/// The claims with which a client subscribes, besides those of [`Grant`].
#[derive(Deserialize)]
struct SubscriptionClaims {
    sub: Option<String>,
    channel: String,
}

pub fn subscription(
    claims: &[u8],
    expire_at: Option<u64>,
) -> Result<SubscriptionToken, TokenError> {
    let SubscriptionClaims { sub, channel } = read(claims)?;
    let grant: Grant = read(claims)?;
    Ok(SubscriptionToken {
        user: sub.unwrap_or_default(),
        channel,
        grant: Grant { expire_at, ..grant },
    })
}

pub fn read<T: DeserializeOwned>(claims: &[u8]) -> Result<T, TokenError> {
    serde_json::from_slice(claims).map_err(|_| TokenError::Invalid)
}
