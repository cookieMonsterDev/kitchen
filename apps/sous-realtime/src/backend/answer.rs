//! The answers of the backend, with the fields of Centrifugo's proxy responses. As there, a field
//! that is `null` counts as one that is missing.

use std::collections::BTreeMap;

use base64::DecodeError;
use bytes::Bytes;
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

use super::PublishGrant;
use crate::{
    access::{Admission, Credentials, Extension, Grant, end, payload},
    codes::{ClientError, Disconnect, Refusal},
    config::safe_hint,
    node::PublishOptions,
};

/// What the backend decided. `None` when it says nothing against the wish of the client, but gives
/// no result either.
pub type Answer<T> = Result<Option<T>, Refusal>;

/// Says what is wrong with an answer, without quoting it.
#[derive(Debug, PartialEq, Eq)]
pub struct Invalid(pub String);

#[derive(Deserialize)]
struct AnswerFields<'a> {
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    error: Option<ClientError>,
    disconnect: Option<Disconnect>,
}

pub fn read<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<Answer<T>, Invalid> {
    let answer: AnswerFields = read_object(body)?;
    if let Some(disconnect) = answer.disconnect {
        return Ok(Err(disconnect.into()));
    }
    if let Some(error) = answer.error {
        return Ok(Err(error.into()));
    }
    let result = answer.result.map(|json| read_object(json.get().as_bytes()));
    Ok(Ok(result.transpose()?))
}

fn read_object<'a, T: Deserialize<'a>>(json: &'a [u8]) -> Result<T, Invalid> {
    // Serde would also take a list of the values of the fields. A backend in PHP easily sends an
    // empty one, and it must not be taken for a permission.
    if !json.trim_ascii_start().starts_with(b"{") {
        return Err(Invalid("expected an object".to_owned()));
    }
    serde_json::from_slice(json).map_err(|error| {
        let message = error.to_string();
        // The position does not count from the start of the answer.
        let message = message.rsplit_once(" at line ").map(|(message, _)| message);
        let hint = message.and_then(safe_hint);
        Invalid(hint.unwrap_or_else(|| "not valid JSON for this answer".to_owned()))
    })
}

/// For data, where `null` is a value like any other, and only a missing field is none.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::deserialize(deserializer).map(Some)
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "ConnectFields")]
pub struct ConnectResult(pub Admission);

#[derive(Default, Deserialize)]
#[serde(default)]
struct ConnectFields {
    user: Option<String>,
    expire_at: Option<u64>,
    info: Option<Box<RawValue>>,
    b64info: Option<String>,
    #[serde(deserialize_with = "present")]
    data: Option<Box<RawValue>>,
    b64data: Option<String>,
    channels: Option<Vec<String>>,
    subs: Option<BTreeMap<String, Option<Grant>>>,
    meta: Option<Box<RawValue>>,
}

impl TryFrom<ConnectFields> for ConnectResult {
    type Error = DecodeError;

    fn try_from(fields: ConnectFields) -> Result<Self, Self::Error> {
        let channels = fields.channels.unwrap_or_default().into_iter();
        let mut subscriptions: BTreeMap<_, _> = channels
            .map(|channel| (channel, Grant::default()))
            .collect();
        let with_options = fields.subs.unwrap_or_default().into_iter();
        subscriptions
            .extend(with_options.map(|(channel, grant)| (channel, grant.unwrap_or_default())));
        Ok(Self(Admission {
            credentials: Credentials {
                user: fields.user.unwrap_or_default(),
                info: payload(fields.info, fields.b64info)?,
                meta: payload(fields.meta, None)?,
                expire_at: end(fields.expire_at),
            },
            data: payload(fields.data, fields.b64data)?,
            subscriptions: subscriptions.into_iter().collect(),
        }))
    }
}

/// The answer about a connection or a subscription that is about to end.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RefreshFields")]
pub struct RefreshResult {
    pub is_expired: bool,
    pub extension: Extension,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RefreshFields {
    expired: Option<bool>,
    expire_at: Option<u64>,
    info: Option<Box<RawValue>>,
    b64info: Option<String>,
    meta: Option<Box<RawValue>>,
}

impl TryFrom<RefreshFields> for RefreshResult {
    type Error = DecodeError;

    fn try_from(fields: RefreshFields) -> Result<Self, Self::Error> {
        Ok(Self {
            is_expired: fields.expired.unwrap_or_default(),
            extension: Extension {
                expire_at: end(fields.expire_at),
                info: not_empty(payload(fields.info, fields.b64info)?),
                meta: not_empty(payload(fields.meta, None)?),
            },
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct PublishFields {
    #[serde(deserialize_with = "present")]
    data: Option<Box<RawValue>>,
    b64data: Option<String>,
    skip_history: Option<bool>,
    tags: Option<BTreeMap<String, String>>,
    idempotency_key: Option<String>,
    version: Option<u64>,
    version_epoch: Option<String>,
}

impl TryFrom<PublishFields> for PublishGrant {
    type Error = DecodeError;

    fn try_from(fields: PublishFields) -> Result<Self, Self::Error> {
        Ok(Self {
            data: not_empty(payload(fields.data, fields.b64data)?),
            tags: fields.tags.unwrap_or_default(),
            options: PublishOptions {
                idempotency_key: fields.idempotency_key.filter(|key| !key.is_empty()),
                skip_history: fields.skip_history.unwrap_or_default(),
                version: fields.version.unwrap_or_default(),
                version_epoch: fields.version_epoch.unwrap_or_default(),
            },
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RpcFields")]
pub struct RpcResult(pub Bytes);

#[derive(Default, Deserialize)]
#[serde(default)]
struct RpcFields {
    #[serde(deserialize_with = "present")]
    data: Option<Box<RawValue>>,
    b64data: Option<String>,
}

impl TryFrom<RpcFields> for RpcResult {
    type Error = DecodeError;

    fn try_from(fields: RpcFields) -> Result<Self, Self::Error> {
        payload(fields.data, fields.b64data).map(Self)
    }
}

fn not_empty(payload: Bytes) -> Option<Bytes> {
    Some(payload).filter(|payload| !payload.is_empty())
}
