//! IDs, times, and the small sets of values that the database has as numbers.

use std::{
    borrow::Borrow,
    fmt::{self, Debug, Display, Formatter},
    ops::Deref,
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::digest::{Context, SHA256};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Unix time in milliseconds.
pub type Millis = i64;

/// The random number of a running node. Rows that it works on hold it as their lease.
pub type NodeId = i64;

/// The first half of a SHA-256.
pub type Digest = [u8; 16];

/// The time of the system, which can jump. Deadlines within the process use
/// [`tokio::time::Instant`] instead.
pub fn now() -> Millis {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH);
    millis(since_epoch.unwrap_or_default())
}

pub fn millis(duration: Duration) -> Millis {
    duration.as_millis().try_into().unwrap_or(Millis::MAX)
}

/// The time as JSON has it, in RFC 3339. Times that the server does not support become the nearest
/// one that it does.
pub fn timestamp(at: Millis) -> Timestamp {
    let limit = if at < 0 {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    };
    Timestamp::from_millisecond(at).unwrap_or(limit)
}

/// Hashes parts so that other parts with the same joined text have another hash.
pub fn digest(parts: &[&[u8]]) -> Digest {
    let mut context = Context::new(&SHA256);
    for part in parts {
        context.update(&(part.len() as u64).to_be_bytes());
        context.update(part);
    }
    let hash = context.finish();
    *hash.as_ref().first_chunk().expect("a SHA-256 has 32 bytes")
}

/// Hexadecimal digits of an ID or a hash, for the JSON texts of the database.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Hex([u8; 32]);

impl Hex {
    pub fn of(bytes: &[u8; 16]) -> Self {
        let mut digits = [0; 32];
        hex::encode_to_slice(bytes, &mut digits).expect("twice as many digits as bytes");
        Self(digits)
    }

    pub fn as_str(&self) -> &str {
        str::from_utf8(&self.0).expect("hexadecimal digits are ASCII")
    }
}

impl Debug for Hex {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for Hex {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// UUIDs of version 7, so they sort by the time of their creation. In text, a prefix says what they
/// name.
macro_rules! ids {
    ($($(#[$doc:meta])* $name:ident, $prefix:literal;)*) => { $(
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub [u8; 16]);

        impl $name {
            pub const PREFIX: &str = $prefix;

            /// A new ID. The IDs that [`Self::nth`] makes from it are also free.
            pub fn new() -> Self {
                Self(new_id())
            }

            /// The time of its creation.
            pub fn created_at(self) -> Millis {
                (u128::from_be_bytes(self.0) >> 80) as Millis
            }

            /// Comes before all IDs of this time or later, and after all earlier ones.
            pub fn first_at(at: Millis) -> Self {
                Self(((at.max(0) as u128) << 80).to_be_bytes())
            }

            pub fn hex(self) -> Hex {
                Hex::of(&self.0)
            }

            /// Reads the digits of [`Self::hex`].
            pub fn from_hex(digits: &str) -> Result<Self, InvalidId> {
                parse_id(digits).map(Self)
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                write!(formatter, "{}{}", Self::PREFIX, self.hex().as_str())
            }
        }

        impl Debug for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                Display::fmt(self, formatter)
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;

            fn from_str(text: &str) -> Result<Self, InvalidId> {
                let digits = text.strip_prefix(Self::PREFIX).ok_or(InvalidId)?;
                parse_id(digits).map(Self)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }
    )* };
}

ids! {
    MessageId, "msg_";
    CampaignId, "cmp_";
    /// Also the `webhook-id` of the request with the batch.
    EventBatchId, "evt_";
}

impl MessageId {
    /// The ID of the message with this position in a request whose first one has this ID. So one row
    /// can name all messages of a request.
    pub fn nth(self, position: u32) -> Self {
        Self((u128::from_be_bytes(self.0) + u128::from(position)).to_be_bytes())
    }
}

impl CampaignId {
    pub fn nth(self, position: u32) -> Self {
        Self((u128::from_be_bytes(self.0) + u128::from(position)).to_be_bytes())
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an ID of this kind")]
pub struct InvalidId;

/// Clears the highest of the last 62 random bits, so that adding a position never reaches the bits
/// before them.
fn new_id() -> [u8; 16] {
    let mut id = Uuid::now_v7().into_bytes();
    id[8] &= !0x20;
    id
}

fn parse_id(digits: &str) -> Result<[u8; 16], InvalidId> {
    let mut id = [0; 16];
    let is_lower_case = !digits.bytes().any(|digit| digit.is_ascii_uppercase());
    hex::decode_to_slice(digits, &mut id).map_err(|_| InvalidId)?;
    is_lower_case.then_some(id).ok_or(InvalidId)
}

/// The ID of a device whose app did not choose one.
pub fn new_device_id() -> Box<str> {
    format!("dev_{}", Hex::of(&new_id()).as_str()).into()
}

/// What makes a notification replace another one on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReplaceId(pub Digest);

impl ReplaceId {
    pub fn of(app: &AppName, replace_key: &str) -> Self {
        Self(digest(&[app.as_bytes(), replace_key.as_bytes()]))
    }

    /// Deterministic replace ID for a notification group, domain-separated from `replace_key`.
    pub fn of_group(app: &AppName, group: &str) -> Self {
        Self(digest(&[b"group", app.as_bytes(), group.as_bytes()]))
    }

    /// That of the silent updates that clear notifications. Each has all that the one before had.
    pub fn of_clears(app: &AppName) -> Self {
        Self(digest(&[b"clear", app.as_bytes(), b""]))
    }

    /// 22 characters, which fit in `apns-collapse-id`, the `tag` of Android and the `Topic` of Web
    /// Push.
    pub fn text(self) -> String {
        BASE64_URL_SAFE_NO_PAD.encode(self.0)
    }
}

/// Without a replace key, a message only replaces its own repeats.
impl From<MessageId> for ReplaceId {
    fn from(id: MessageId) -> Self {
        Self(id.0)
    }
}

impl Serialize for ReplaceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Hex::of(&self.0).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ReplaceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let digits = <&str>::deserialize(deserializer)?;
        parse_id(digits)
            .map(Self)
            .map_err(|_| serde::de::Error::custom("expected 32 hexadecimal digits"))
    }
}

/// The name of an app in the configuration.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct AppName(Arc<str>);

impl From<&str> for AppName {
    fn from(name: &str) -> Self {
        Self(name.into())
    }
}

impl Deref for AppName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for AppName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Display for AppName {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Debug for AppName {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A value that this version does not know. A newer node may have stored it.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown {0}")]
pub struct Unknown(pub &'static str);

/// Defines values with their number in the database, which never changes, and their name in JSON.
macro_rules! numbered {
    ($($(#[$doc:meta])* $kind:ident { $($(#[$value_doc:meta])* $value:ident = $number:literal $name:literal,)* })*) => { $(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $kind { $($(#[$value_doc])* $value = $number,)* }

        impl $kind {
            pub const ALL: &[Self] = &[$(Self::$value,)*];

            pub const fn number(self) -> i64 {
                self as i64
            }

            pub const fn name(self) -> &'static str {
                match self { $(Self::$value => $name,)* }
            }
        }

        impl TryFrom<i64> for $kind {
            type Error = Unknown;

            fn try_from(number: i64) -> Result<Self, Unknown> {
                match number {
                    $($number => Ok(Self::$value),)*
                    _ => Err(Unknown(stringify!($kind))),
                }
            }
        }

        impl FromStr for $kind {
            type Err = Unknown;

            fn from_str(name: &str) -> Result<Self, Unknown> {
                match name {
                    $($name => Ok(Self::$value),)*
                    _ => Err(Unknown(stringify!($kind))),
                }
            }
        }

        impl Serialize for $kind {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.name())
            }
        }
    )* };
}

numbered! {
    /// The capacity that work uses on a node. Each shared resource serves them in this order.
    Lane {
        Urgent = 0 "urgent",
        Direct = 1 "direct",
        Campaign = 2 "campaign",
    }

    Urgency {
        Low = 0 "low",
        Normal = 1 "normal",
        Urgent = 2 "urgent",
    }

    Platform {
        Ios = 1 "ios",
        Macos = 2 "macos",
        Android = 3 "android",
        Web = 4 "web",
        Harmonyos = 5 "harmonyos",
        Kaios = 6 "kaios",
        UbuntuTouch = 7 "ubuntu_touch",
        Linux = 8 "linux",
        Windows = 9 "windows",
    }

    ProviderKind {
        Apns = 1 "apns",
        Fcm = 2 "fcm",
        WebPush = 3 "web_push",
        Hms = 4 "hms",
        Harmonyos = 5 "harmonyos",
        UbuntuTouch = 6 "ubuntu_touch",
        Wns = 7 "wns",
        Socket = 8 "socket",
    }

    CampaignStatus {
        Scheduled = 0 "scheduled",
        Running = 1 "running",
        Paused = 2 "paused",
        Finished = 3 "finished",
        Cancelled = 4 "cancelled",
    }

    /// With its number in the statement that lists them.
    EventBatchStatus {
        Waiting = 0 "waiting",
        Sending = 1 "sending",
        Failed = 2 "failed",
    }

    /// The state of a message or a delivery. Those from 100 are never stored.
    Status {
        Accepted = 1 "accepted",
        Failed = 2 "failed",
        Skipped = 3 "skipped",
        Cancelled = 4 "cancelled",
        Expired = 5 "expired",
        Replaced = 6 "replaced",
        Queued = 100 "queued",
        Waiting = 101 "waiting",
        Sending = 102 "sending",
    }
}

impl ProviderKind {
    /// The platforms whose payload shapes this provider checks when a message is accepted.
    pub const fn platforms(self) -> &'static [Platform] {
        match self {
            Self::Apns => &[Platform::Ios],
            Self::Fcm => &[Platform::Android, Platform::Ios],
            Self::WebPush => &[Platform::Web],
            Self::Hms => &[Platform::Android, Platform::Harmonyos],
            Self::Harmonyos => &[Platform::Harmonyos],
            Self::UbuntuTouch => &[Platform::UbuntuTouch],
            Self::Wns => &[Platform::Windows],
            Self::Socket => &[Platform::Linux, Platform::Android],
        }
    }
}

impl Urgency {
    /// The lane of a message to named users or devices.
    pub fn lane(self) -> Lane {
        match self {
            Self::Urgent => Lane::Urgent,
            Self::Low | Self::Normal => Lane::Direct,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_has_the_time_of_its_creation() {
        let before = now();
        let id = MessageId::new();
        assert!((before..=now()).contains(&id.created_at()));
        assert!(MessageId::first_at(id.created_at()) <= id);
        assert!(MessageId::first_at(id.created_at() + 1) > id);
        assert_eq!(MessageId::first_at(-1), MessageId([0; 16]));
    }

    #[test]
    fn an_id_is_a_uuid_of_version_7() {
        for _ in 0..1000 {
            let id = Uuid::from_bytes(MessageId::new().0);
            assert_eq!(id.get_version_num(), 7);
            assert_eq!(id.get_variant(), uuid::Variant::RFC4122);
        }
    }

    #[test]
    fn the_messages_of_a_request_follow_each_other() {
        let mut highest = MessageId::new();
        for byte in &mut highest.0[8..] {
            *byte = 0xff;
        }
        highest.0[8] = 0x9f;
        for first in [MessageId::new(), highest] {
            assert_eq!(first.nth(0), first);
            let last = Uuid::from_bytes(first.nth(u32::MAX).0);
            assert_eq!(last.get_variant(), uuid::Variant::RFC4122);
            assert!(first.nth(1) > first && first.nth(2) > first.nth(1));
            assert_eq!(first.nth(999).created_at(), first.created_at());
        }
    }

    #[test]
    fn reads_only_ids_of_its_kind() {
        let id = MessageId::new();
        let text = id.to_string();
        assert_eq!(text.len(), 36);
        assert_eq!(text.parse(), Ok(id));
        assert_eq!(MessageId::from_hex(id.hex().as_str()), Ok(id));
        assert_eq!(text.parse::<EventBatchId>(), Err(InvalidId));
        for wrong in [
            "",
            "msg_",
            &text[..35],
            &format!("{text}0"),
            &text
                .to_uppercase()
                .replace("MSG_", "msg_")
                .replace('0', "A"),
            &text.replace("msg_", ""),
        ] {
            assert_eq!(wrong.parse::<MessageId>(), Err(InvalidId), "{wrong}");
        }
    }

    #[test]
    fn a_device_id_is_new_each_time() {
        assert_ne!(new_device_id(), new_device_id());
        assert_eq!(new_device_id().len(), 36);
    }

    #[test]
    fn a_digest_depends_on_where_the_parts_end() {
        assert_ne!(digest(&[b"ab", b"c"]), digest(&[b"a", b"bc"]));
        assert_ne!(digest(&[b"ab"]), digest(&[b"ab", b""]));
        assert_eq!(digest(&[b"a", b"b"]), digest(&[b"a", b"b"]));
    }

    #[test]
    fn a_replace_id_fits_each_provider() {
        let id = ReplaceId::of(&"shop".into(), "order-1");
        assert_eq!(id.text().len(), 22);
        assert_ne!(id, ReplaceId::of(&"blog".into(), "order-1"));
        let message = MessageId::new();
        assert_eq!(ReplaceId::from(message).0, message.0);
    }

    /// Stored rows and answers of the API depend on them.
    #[test]
    fn numbers_and_names_stay_the_same() {
        let values = |numbers: &[(i64, &'static str)]| numbers.to_vec();
        macro_rules! check {
            ($kind:ident, $expected:expr) => {
                let all = $kind::ALL
                    .iter()
                    .map(|value| (value.number(), value.name()));
                assert_eq!(all.collect::<Vec<_>>(), values(&$expected));
                for value in $kind::ALL {
                    assert_eq!($kind::try_from(value.number()), Ok(*value));
                    assert_eq!(value.name().parse(), Ok(*value));
                }
                assert_eq!($kind::try_from(99), Err(Unknown(stringify!($kind))));
                assert!("".parse::<$kind>().is_err());
            };
        }
        check!(Lane, [(0, "urgent"), (1, "direct"), (2, "campaign")]);
        check!(Urgency, [(0, "low"), (1, "normal"), (2, "urgent")]);
        check!(
            Platform,
            [
                (1, "ios"),
                (2, "macos"),
                (3, "android"),
                (4, "web"),
                (5, "harmonyos"),
                (6, "kaios"),
                (7, "ubuntu_touch"),
                (8, "linux"),
                (9, "windows"),
            ]
        );
        check!(
            ProviderKind,
            [
                (1, "apns"),
                (2, "fcm"),
                (3, "web_push"),
                (4, "hms"),
                (5, "harmonyos"),
                (6, "ubuntu_touch"),
                (7, "wns"),
                (8, "socket"),
            ]
        );
        check!(
            CampaignStatus,
            [
                (0, "scheduled"),
                (1, "running"),
                (2, "paused"),
                (3, "finished"),
                (4, "cancelled"),
            ]
        );
        check!(
            Status,
            [
                (1, "accepted"),
                (2, "failed"),
                (3, "skipped"),
                (4, "cancelled"),
                (5, "expired"),
                (6, "replaced"),
                (100, "queued"),
                (101, "waiting"),
                (102, "sending"),
            ]
        );
    }

    #[test]
    fn times_are_in_rfc_3339() {
        let text = |at| timestamp(at).to_string();
        assert_eq!(text(1_798_538_400_012), "2026-12-29T10:00:00.012Z");
        assert_eq!(timestamp(Millis::MAX), Timestamp::MAX);
        assert_eq!(timestamp(Millis::MIN), Timestamp::MIN);
    }
}
