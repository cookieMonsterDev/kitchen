//! What a client is given: by its token, by the backend, or through the server API.

use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Lets a client connect.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Admission {
    pub credentials: Credentials,
    /// For the client, with the reply to `connect`.
    pub data: Bytes,
    /// The channels to which the server subscribes the client.
    pub subscriptions: Vec<(String, Grant)>,
}

/// What a token or the backend says about a client that wants to connect. The connection gets its
/// identity from it when `connect` is accepted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credentials {
    /// Empty for an anonymous connection.
    pub user: String,
    /// What other clients see of the connection, in publications and presence.
    pub info: Bytes,
    /// JSON that only the backend sees.
    pub meta: Bytes,
    /// The Unix time in seconds at which they end, unless they are refreshed.
    pub expire_at: Option<u64>,
    /// Whether others may not know the status of the user. `None` changes nothing.
    pub is_hidden: Option<bool>,
}

/// Lets a client subscribe to a channel. The JSON is that of subscription tokens and of the answers
/// of the backend. The server API has the same fields, but reads names in it without regard to
/// their case, so it does that by itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "GrantFields", into = "GrantFields")]
pub struct Grant {
    /// What other clients in the channel see of this one, in publications and presence.
    pub info: Bytes,
    /// For the client, with the reply to `subscribe`.
    pub data: Bytes,
    /// The Unix time in seconds at which the subscription ends, unless it is refreshed.
    pub expire_at: Option<u64>,
    /// The users whose status the client may see, if that is what it subscribes to.
    pub ids: Option<Vec<String>>,
    pub overrides: Overrides,
}

/// Replaces settings of the namespace for one subscription.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Overrides {
    #[serde(with = "bool_value")]
    pub presence: Option<bool>,
    #[serde(with = "bool_value")]
    pub join_leave: Option<bool>,
    #[serde(with = "bool_value")]
    pub force_push_join_leave: Option<bool>,
    #[serde(with = "bool_value")]
    pub force_positioning: Option<bool>,
    #[serde(with = "bool_value")]
    pub force_recovery: Option<bool>,
    /// Whether the client may say what it does in the channel.
    #[serde(with = "bool_value")]
    pub activity: Option<bool>,
}

/// New credentials for a connection, or a longer time for a subscription.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extension {
    pub expire_at: Option<u64>,
    /// Replaces the earlier one.
    pub info: Option<Bytes>,
    /// Replaces the earlier one. Only connections have it.
    pub meta: Option<Bytes>,
    /// Changes whether others may not know the status of the user. Only connections have it.
    pub is_hidden: Option<bool>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct GrantFields {
    info: Option<Box<RawValue>>,
    b64info: Option<String>,
    data: Option<Box<RawValue>>,
    b64data: Option<String>,
    expire_at: Option<u64>,
    ids: Option<Vec<String>>,
    r#override: Option<Overrides>,
}

impl TryFrom<GrantFields> for Grant {
    type Error = base64::DecodeError;

    fn try_from(fields: GrantFields) -> Result<Self, Self::Error> {
        Ok(Self {
            info: payload(fields.info, fields.b64info)?,
            data: payload(fields.data, fields.b64data)?,
            expire_at: end(fields.expire_at),
            ids: fields.ids,
            overrides: fields.r#override.unwrap_or_default(),
        })
    }
}

impl From<Grant> for GrantFields {
    fn from(grant: Grant) -> Self {
        let base64 = |payload: &Bytes| {
            let text = || BASE64_STANDARD.encode(payload);
            (!payload.is_empty()).then(text)
        };
        Self {
            info: None,
            b64info: base64(&grant.info),
            data: None,
            b64data: base64(&grant.data),
            expire_at: grant.expire_at,
            ids: grant.ids,
            r#override: Some(grant.overrides),
        }
    }
}

/// The payload of a pair of fields such as `data` and `b64data`. The second holds base64 of what
/// need not be JSON, and is used if both are there.
pub fn payload(
    json: Option<Box<RawValue>>,
    base64: Option<String>,
) -> Result<Bytes, base64::DecodeError> {
    match base64 {
        Some(text) if !text.is_empty() => BASE64_STANDARD.decode(text).map(Into::into),
        _ => Ok(json.map_or_else(Bytes::new, |json| {
            String::from(Box::<str>::from(json)).into()
        })),
    }
}

/// The channels to which the server subscribes a client that connects: those that are only named,
/// and those with something of their own.
pub fn chosen_channels(
    names: Option<Vec<String>>,
    with_grants: Option<BTreeMap<String, Option<Grant>>>,
) -> Vec<(String, Grant)> {
    let names = names.unwrap_or_default().into_iter();
    let mut channels: BTreeMap<_, _> = names.map(|name| (name, Grant::default())).collect();
    let with_grants = with_grants.unwrap_or_default().into_iter();
    channels.extend(with_grants.map(|(name, grant)| (name, grant.unwrap_or_default())));
    channels.into_iter().collect()
}

/// The time of the clock, as [`Credentials::expire_at`] has it.
pub fn unix_seconds() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |time| time.as_secs())
}

/// Whether something that ends at this time is over.
pub fn is_over(expire_at: Option<u64>) -> bool {
    expire_at.is_some_and(|time| time <= unix_seconds())
}

/// Zero means that there is no end.
pub fn end(expire_at: Option<u64>) -> Option<u64> {
    expire_at.filter(|time| *time > 0)
}

/// `null`, or an object with a boolean.
mod bool_value {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct BoolValue {
        #[serde(default)]
        value: bool,
    }

    pub fn serialize<S: Serializer>(
        value: &Option<bool>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let value = value.map(|value| BoolValue { value });
        value.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<bool>, D::Error> {
        let value = Option::<BoolValue>::deserialize(deserializer)?;
        Ok(value.map(|value| value.value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_grant() {
        let grant: Grant = serde_json::from_str(
            r#"{
                "channel": "news",
                "info": {"name": "Ann"},
                "b64data": "AAE=",
                "expire_at": 1700000000,
                "ids": ["7"],
                "override": {
                    "presence": {"value": true}, "join_leave": {}, "force_recovery": null,
                    "activity": {"value": false}
                }
            }"#,
        )
        .unwrap();
        let expected = Grant {
            info: Bytes::from_static(br#"{"name": "Ann"}"#),
            data: Bytes::from_static(&[0, 1]),
            expire_at: Some(1_700_000_000),
            ids: Some(vec!["7".to_owned()]),
            overrides: Overrides {
                presence: Some(true),
                join_leave: Some(false),
                activity: Some(false),
                ..Overrides::default()
            },
        };
        assert_eq!(grant, expected);
        // Nodes tell each other about it.
        let copy = serde_json::to_string(&grant).unwrap();
        assert_eq!(serde_json::from_str::<Grant>(&copy).unwrap(), expected);
    }

    #[test]
    fn absent_fields_change_nothing() {
        for json in [
            "{}",
            r#"{"info":null,"b64data":"","expire_at":0,"override":null}"#,
        ] {
            let grant: Grant = serde_json::from_str(json).unwrap();
            assert_eq!(grant, Grant::default(), "{json}");
        }
        assert!(serde_json::from_str::<Grant>(r#"{"b64info":"?"}"#).is_err());
    }
}
