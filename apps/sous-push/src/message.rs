//! What moves through the pipeline: messages, the devices of their recipients, and how each delivery
//! ended.

use std::{
    collections::BTreeMap,
    fmt::{self, Debug, Formatter},
    ops::RangeInclusive,
    sync::Arc,
    time::Duration,
};

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use http::uri::Authority;
use reqwest::Url;
use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeSeq};
use serde_json::value::RawValue;

use crate::{
    model::{
        AppName, CampaignId, Digest, Lane, MessageId, Millis, Platform, ProviderKind, ReplaceId,
        Status, Unknown, Urgency, digest,
    },
    reason::{Reason, StoredReason},
    story::{Story, Words},
};

/// What the user sees, and the data for the app. Only `open_messages` stores it.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Content {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Box<str>>,
    /// An object whose values are strings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<Box<str>>,
    /// Boxed so a plain message stays as small as without optional features.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extras: Option<Box<Extras>>,
}

/// Optional content fields used by rich notifications, templates, clear-everywhere, Live Activities
/// and backend-sealed encryption.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Extras {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<Box<str>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge: Option<u32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_silent: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub clear: Vec<ReplaceId>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub translations: BTreeMap<Box<str>, Texts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_language: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sealed: BTreeMap<Box<str>, Box<str>>,
    /// UnifiedPush endpoint confirmation code sent only in internal confirmation pushes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm: Option<Box<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub id: Box<str>,
    pub title: Box<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<Box<str>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Texts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Box<str>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Activity {
    pub event: ActivityEvent,
    pub kind: Box<str>,
    pub name: Box<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<Box<str>>,
    /// Broadcast channel storage policy (`0` = no storage, `1` = keep latest). Set only for
    /// broadcast channel updates and ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stores: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attributes: Option<Box<RawValue>>,
    pub state: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_at: Option<Millis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dismiss_at: Option<Millis>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityEvent {
    Start,
    Update,
    End,
}

impl Extras {
    pub fn size(&self) -> usize {
        let texts = [&self.image, &self.sound, &self.fallback_language];
        let mut bytes: usize = texts.into_iter().flatten().map(|text| text.len()).sum();
        for action in &self.actions {
            bytes += action.id.len() + action.title.len();
            bytes += action.link.as_ref().map_or(0, |link| link.len());
        }
        bytes += self.clear.len() * size_of::<ReplaceId>();
        for (language, texts) in &self.translations {
            bytes += language.len();
            bytes += [&texts.title, &texts.subtitle, &texts.text]
                .into_iter()
                .flatten()
                .map(|text| text.len())
                .sum::<usize>();
        }
        if let Some(activity) = &self.activity {
            bytes += activity.kind.len()
                + activity.name.len()
                + activity.channel.as_ref().map_or(0, |name| name.len())
                + activity
                    .attributes
                    .as_ref()
                    .map_or(0, |value| value.get().len())
                + activity.state.get().len();
        }
        for (device, sealed) in &self.sealed {
            bytes += device.len() + sealed.len();
        }
        if let Some(code) = &self.confirm {
            bytes += code.len();
        }
        bytes
    }
}

impl Content {
    /// Whether only the app gets it, and nobody sees anything.
    pub fn is_silent(&self) -> bool {
        self.extras.as_ref().is_some_and(|extras| extras.is_silent)
    }

    /// Whether the backend supplied pre-encrypted per-device payloads (`sealed`).
    pub fn is_backend_sealed(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|extras| !extras.sealed.is_empty())
    }

    /// Whether this is an internal UnifiedPush endpoint confirmation message.
    pub fn is_confirmation(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|extras| extras.confirm.is_some())
    }

    /// The bytes of all texts.
    pub fn size(&self) -> usize {
        let texts = [&self.title, &self.subtitle, &self.text, &self.link];
        let data = self.data.as_ref().map_or(0, |data| data.get().len());
        let extras = self.extras.as_ref().map_or(0, |extras| extras.size());
        data + extras
            + texts
                .into_iter()
                .flatten()
                .map(|text| text.len())
                .sum::<usize>()
    }
}

impl Debug for Content {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("Content(hidden)")
    }
}

/// A user, or one device of a user. In JSON `["user"]` or `["user", "device"]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Recipient {
    pub user: Box<str>,
    pub device: Option<Box<str>>,
}

impl Serialize for Recipient {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let names = [Some(&self.user), self.device.as_ref()];
        let mut names = names.into_iter().flatten();
        let mut sequence = serializer.serialize_seq(Some(names.clone().count()))?;
        names.try_for_each(|name| sequence.serialize_element(name))?;
        sequence.end()
    }
}

impl<'de> Deserialize<'de> for Recipient {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut names = Vec::<Box<str>>::deserialize(deserializer)?.into_iter();
        match (names.next(), names.next(), names.next()) {
            (Some(user), device, None) => Ok(Self { user, device }),
            _ => Err(serde::de::Error::custom(
                "a recipient is a user, or a user and a device",
            )),
        }
    }
}

/// The longest time in which a message can be sent, because FCM and the push services of browsers keep
/// one no longer.
pub const MAX_LIFE: Duration = Duration::from_hours(28 * 24);

/// Which campaign and batch an open message belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InCampaign {
    pub id: CampaignId,
    pub part: u16,
    pub batch: u32,
}

/// Optional per-message delivery settings stored as JSON in `open_messages.options`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_at: Option<Millis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_at_local: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<Box<str>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub only_when_needed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_after: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<u32>,
    /// True for internal UnifiedPush endpoint confirmation pushes, which bypass confirmation
    /// gating and do not appear in user message history or `message.*` webhooks.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_confirmation: bool,
}

/// Positions in `Message::recipients` that a campaign batch no longer serves, stored as `"0-255,300,"`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Positions(pub Vec<RangeInclusive<u16>>);

impl Positions {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, position: u16) -> bool {
        self.0.iter().any(|range| range.contains(&position))
    }

    pub fn parse(stored: Option<&str>) -> Self {
        let Some(stored) = stored else {
            return Self::default();
        };
        let mut ranges = Vec::new();
        for part in stored.split(',').filter(|part| !part.is_empty()) {
            let parsed = match part.split_once('-') {
                Some((start, end)) => start
                    .parse::<u16>()
                    .ok()
                    .zip(end.parse::<u16>().ok())
                    .filter(|(start, end)| start <= end)
                    .map(|(start, end)| start..=end),
                None => part.parse::<u16>().ok().map(|single| single..=single),
            };
            if let Some(range) = parsed {
                ranges.push(range);
            }
        }
        Self(ranges)
    }

    pub fn format(&self) -> String {
        let mut text = String::new();
        for range in &self.0 {
            if range.start() == range.end() {
                text.push_str(&format!("{},", range.start()));
            } else {
                text.push_str(&format!("{}-{},", range.start(), range.end()));
            }
        }
        text
    }
}

/// A message that this node holds. All its deliveries share it.
#[derive(Debug)]
pub struct Message {
    pub id: MessageId,
    pub app: AppName,
    pub lane: Lane,
    pub urgency: Urgency,
    pub category: Option<Box<str>>,
    /// `None` without a replace key. See [`Self::replaces`].
    pub replace_id: Option<ReplaceId>,
    pub expires_at: Millis,
    /// Those that this node has to serve. For a retry, only the one that waited.
    pub recipients: Vec<Recipient>,
    pub content: Content,
    /// Whether some of its deliveries ended or wait already, also of recipients that were erased since.
    pub is_partial: bool,
    /// Of the whole message, such as a wait for room in memory.
    pub story: Story,
    pub traceparent: Option<Box<str>>,
    pub campaign: Option<InCampaign>,
    pub options: Option<Box<Options>>,
    pub done: Positions,
}

impl Message {
    /// What the provider gets, so that a repeat of this message replaces the first notification.
    pub fn replaces(&self) -> ReplaceId {
        self.replace_id.unwrap_or_else(|| self.id.into())
    }

    /// When the message becomes due: `send_at` when planned for later, else the time in its ID.
    pub fn due_at(&self) -> Millis {
        self.options
            .as_deref()
            .and_then(|options| options.send_at)
            .unwrap_or_else(|| self.id.created_at())
    }

    /// Whether this message is an internal UnifiedPush endpoint confirmation push.
    pub fn is_confirmation(&self) -> bool {
        self.content.is_confirmation()
            || self
                .options
                .as_deref()
                .is_some_and(|options| options.is_confirmation)
    }

    /// About the bytes that it needs in memory.
    pub fn memory(&self) -> usize {
        let recipients = self.recipients.iter().map(|recipient| {
            let device = recipient.device.as_ref().map_or(0, |device| device.len());
            size_of::<Recipient>() + recipient.user.len() + device
        });
        size_of::<Self>() + self.content.size() + recipients.sum::<usize>()
    }
}

/// Public encryption key and auth secret of a device (for optional end-to-end encryption).
#[derive(Clone, PartialEq, Eq)]
pub struct Keys {
    pub p256dh: [u8; 65],
    pub auth: [u8; 16],
}

impl Debug for Keys {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("Keys(hidden)")
    }
}

/// A device as the loader reads it.
#[derive(Clone, Debug)]
pub struct Device {
    pub user: Box<str>,
    pub id: Box<str>,
    pub platform: Platform,
    /// `None` for a removed device, and for one that this version cannot read.
    pub address: Option<Address>,
    pub removed: Option<(Millis, StoredReason)>,
    pub language: Option<Box<str>>,
    pub time_zone: Option<Box<str>>,
    pub registered_at: Millis,
    pub encryption: Option<Box<Keys>>,
    pub is_confirmed: bool,
}

impl Device {
    /// One that a node of another version may be able to read. Nothing depends on its platform.
    pub fn unreadable(user: Box<str>, id: Box<str>) -> Self {
        Self {
            user,
            id,
            platform: Platform::Web,
            address: None,
            removed: None,
            language: None,
            time_zone: None,
            registered_at: 0,
            encryption: None,
            is_confirmed: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Production,
    Sandbox,
}

/// The two names that Firebase has for an installation of an app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FcmId {
    Token,
    Fid,
}

/// Scheme, host and port of an endpoint, such as `https://push.example:8443`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin(pub Arc<str>);

impl Origin {
    pub fn of(endpoint: &str) -> Option<Self> {
        let origin = Url::parse(endpoint).ok()?.origin();
        origin
            .is_tuple()
            .then(|| Self(origin.ascii_serialization().into()))
    }

    /// Where to connect to. `None` without `https`, and for a host that only some parsers of URLs
    /// accept, such as `push{1}`.
    pub fn authority(&self) -> Option<Authority> {
        self.0.strip_prefix("https://")?.parse().ok()
    }
}

/// Content encoding for Web Push (RFC 8291 `aes128gcm`, or draft-04 `aesgcm` for KaiOS 2.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebPushEncoding {
    #[default]
    Aes128gcm,
    Aesgcm,
}

/// What a provider needs to reach a device. The logs never show it.
#[derive(Clone, PartialEq, Eq)]
pub enum Address {
    Apns {
        token: Box<str>,
        environment: Environment,
    },
    Fcm {
        id: Box<str>,
        kind: FcmId,
    },
    WebPush {
        endpoint: Box<str>,
        origin: Origin,
        p256dh: [u8; 65],
        auth: [u8; 16],
        /// The public key of the app that the browser subscribed with. It accepts no other one.
        vapid_key: Box<[u8; 65]>,
        encoding: WebPushEncoding,
    },
    Hms {
        token: Box<str>,
    },
    Harmonyos {
        token: Box<str>,
    },
    UbuntuTouch {
        token: Box<str>,
    },
    Wns {
        channel: Box<str>,
        origin: Origin,
    },
    Socket,
}

/// The column `details` of a device: what only some providers need.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Details {
    #[serde(skip_serializing_if = "Option::is_none")]
    environment: Option<Environment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<FcmId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    p256dh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vapid_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<WebPushEncoding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encryption: Option<StoredKeys>,
}

#[derive(Serialize, Deserialize)]
struct StoredKeys {
    p256dh: String,
    auth: String,
}

impl Device {
    /// The provider of its address.
    pub fn provider(&self) -> Option<ProviderKind> {
        self.address.as_ref().map(Address::provider)
    }
}

impl Address {
    pub fn provider(&self) -> ProviderKind {
        match self {
            Self::Apns { .. } => ProviderKind::Apns,
            Self::Fcm { .. } => ProviderKind::Fcm,
            Self::WebPush { .. } => ProviderKind::WebPush,
            Self::Hms { .. } => ProviderKind::Hms,
            Self::Harmonyos { .. } => ProviderKind::Harmonyos,
            Self::UbuntuTouch { .. } => ProviderKind::UbuntuTouch,
            Self::Wns { .. } => ProviderKind::Wns,
            Self::Socket => ProviderKind::Socket,
        }
    }

    /// The column `address`: the token, the installation ID or the endpoint.
    pub fn text(&self) -> &str {
        match self {
            Self::Apns { token, .. }
            | Self::Hms { token }
            | Self::Harmonyos { token }
            | Self::UbuntuTouch { token } => token,
            Self::Fcm { id, .. } => id,
            Self::WebPush { endpoint, .. } => endpoint,
            Self::Wns { channel, .. } => channel,
            Self::Socket => "",
        }
    }

    /// The column `details`, as JSON.
    pub fn details(&self) -> String {
        self.details_with_encryption(None)
    }

    /// The column `details`, as JSON, with optional end-to-end encryption keys of the device.
    pub fn details_with_encryption(&self, encryption: Option<&Keys>) -> String {
        let mut details = match self {
            Self::Apns { environment, .. } => Details {
                environment: Some(*environment),
                ..Details::default()
            },
            Self::Fcm { kind, .. } => Details {
                kind: Some(*kind),
                ..Details::default()
            },
            Self::WebPush {
                p256dh,
                auth,
                vapid_key,
                encoding,
                ..
            } => Details {
                p256dh: Some(BASE64_URL_SAFE_NO_PAD.encode(p256dh)),
                auth: Some(BASE64_URL_SAFE_NO_PAD.encode(auth)),
                vapid_key: Some(BASE64_URL_SAFE_NO_PAD.encode(**vapid_key)),
                encoding: (*encoding != WebPushEncoding::Aes128gcm).then_some(*encoding),
                ..Details::default()
            },
            Self::Hms { .. }
            | Self::Harmonyos { .. }
            | Self::UbuntuTouch { .. }
            | Self::Wns { .. }
            | Self::Socket => Details::default(),
        };
        details.encryption = encryption.map(|keys| StoredKeys {
            p256dh: BASE64_URL_SAFE_NO_PAD.encode(keys.p256dh),
            auth: BASE64_URL_SAFE_NO_PAD.encode(keys.auth),
        });
        serde_json::to_string(&details).expect("details have only text")
    }

    /// Reads optional device encryption keys stored inside `details`.
    pub fn read_encryption(details: &str) -> Option<Box<Keys>> {
        let details: Details = serde_json::from_str(details).ok()?;
        let stored = details.encryption?;
        Some(Box::new(Keys {
            p256dh: decode_key(Some(&stored.p256dh))?,
            auth: decode_key(Some(&stored.auth))?,
        }))
    }

    /// Reads the columns of a device.
    pub fn read(provider: ProviderKind, text: &str, details: &str) -> Result<Self, Unknown> {
        const PROBLEM: Unknown = Unknown("address");
        let details: Details = serde_json::from_str(details).map_err(|_| PROBLEM)?;
        let address = match provider {
            ProviderKind::Apns => Self::Apns {
                token: text.into(),
                environment: details.environment.ok_or(PROBLEM)?,
            },
            ProviderKind::Fcm => Self::Fcm {
                id: text.into(),
                kind: details.kind.ok_or(PROBLEM)?,
            },
            ProviderKind::WebPush => Self::WebPush {
                endpoint: text.into(),
                origin: Origin::of(text).ok_or(PROBLEM)?,
                p256dh: decode_key(details.p256dh.as_deref()).ok_or(PROBLEM)?,
                auth: decode_key(details.auth.as_deref()).ok_or(PROBLEM)?,
                vapid_key: decode_key(details.vapid_key.as_deref())
                    .map(Box::new)
                    .ok_or(PROBLEM)?,
                encoding: details.encoding.unwrap_or_default(),
            },
            ProviderKind::Hms => Self::Hms { token: text.into() },
            ProviderKind::Harmonyos => Self::Harmonyos { token: text.into() },
            ProviderKind::UbuntuTouch => Self::UbuntuTouch { token: text.into() },
            ProviderKind::Wns => Self::Wns {
                channel: text.into(),
                origin: Origin::of(text).ok_or(PROBLEM)?,
            },
            ProviderKind::Socket => Self::Socket,
        };
        Ok(address)
    }

    /// Finds the device of an address, which is unique in the server.
    pub fn hash(&self, app: &AppName) -> Digest {
        address_hash(app, self.provider(), self.text())
    }

    /// Unique address hash for deduplication across devices. Direct WebSocket devices have no
    /// external push token, so they return `None` and store `NULL` in `devices.address_hash`.
    pub fn unique_hash(&self, app: &AppName) -> Option<Digest> {
        (!matches!(self, Self::Socket)).then(|| self.hash(app))
    }
}

impl Debug for Address {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "Address({}, hidden)", self.provider().name())
    }
}

/// [`Address::hash`] for a caller that has only the text.
pub fn address_hash(app: &AppName, provider: ProviderKind, text: &str) -> Digest {
    digest(&[app.as_bytes(), provider.name().as_bytes(), text.as_bytes()])
}

/// Reads a key of a browser: base64url, which some clients pad.
pub fn decode_key<const LENGTH: usize>(text: Option<&str>) -> Option<[u8; LENGTH]> {
    let text = text?.trim_end_matches('=');
    let bytes = BASE64_URL_SAFE_NO_PAD.decode(text).ok()?;
    bytes.try_into().ok()
}

/// The end of one delivery, ready to be stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub user: Box<str>,
    /// Empty for a user without a device.
    pub device: Box<str>,
    pub provider: Option<ProviderKind>,
    pub status: Status,
    /// `None` only when it was accepted.
    pub reason: Option<Reason>,
    /// How many requests a provider got.
    pub tries: u32,
    pub finished_at: Millis,
    /// Milliseconds between the last request and its answer. `None` when nothing was sent.
    pub took: Option<u32>,
    pub provider_id: Option<Box<str>>,
    /// The entries before the last try. When the provider gave an answer with a reason, also the end
    /// with this answer. See [`Story::of_delivery`].
    pub story: Story,
}

impl Ended {
    /// Adds the word of the provider to the end.
    pub fn answered(mut self, answer: Words) -> Self {
        if let Ok(step) = self.status.try_into() {
            let mut end = crate::story::Entry::new(step, self.finished_at);
            end.reason = self.reason.map(StoredReason::from);
            self.story.push(end.with_answer(Some(answer)));
        }
        self
    }
}

/// How many deliveries of a message ended in each way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub accepted: u32,
    pub failed: u32,
    pub stopped: u32,
}

impl Counts {
    pub fn add(&mut self, status: Status) {
        match status {
            Status::Accepted => self.accepted += 1,
            Status::Failed => self.failed += 1,
            _ => self.stopped += 1,
        }
    }

    pub fn of(deliveries: &[Ended]) -> Self {
        let mut counts = Self::default();
        for delivery in deliveries {
            counts.add(delivery.status);
        }
        counts
    }
}

/// The end of a message, from the ends of all its deliveries: accepted when one was, otherwise failed
/// when one did, otherwise the end that all share, otherwise skipped. The reason is the one that all
/// deliveries with this end share.
pub fn end_of(
    deliveries: impl Iterator<Item = (Status, Option<Reason>)> + Clone,
) -> (Status, Option<Reason>) {
    let has = |status| deliveries.clone().any(|(other, _)| other == status);
    let mut statuses = deliveries.clone().map(|(status, _)| status);
    let first = statuses.next();
    let status = if has(Status::Accepted) {
        Status::Accepted
    } else if has(Status::Failed) {
        Status::Failed
    } else {
        first
            .filter(|first| statuses.all(|status| status == *first))
            .unwrap_or(Status::Skipped)
    };
    let mut reasons = deliveries
        .filter(|(other, _)| *other == status)
        .map(|(_, reason)| reason);
    let reason = reasons.next().flatten();
    let is_shared = reasons.all(|other| other == reason);
    (status, reason.filter(|_| is_shared))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::{VAPID_KEY, WEB_PUSH_KEYS, web_push};

    #[test]
    fn the_log_shows_no_content_and_no_address() {
        let content: Content =
            serde_json::from_value(json!({ "title": "hunter2", "data": { "a": "hunter2" } }))
                .unwrap();
        assert!(!format!("{content:?}").contains("hunter2"));
        for address in [
            Address::Apns {
                token: "hunter2".into(),
                environment: Environment::Sandbox,
            },
            web_push("https://push.example/hunter2"),
        ] {
            let text = format!("{address:?}");
            assert!(!text.contains("hunter2"), "{text}");
        }
    }

    #[test]
    fn content_keeps_the_text_of_its_data() {
        let stored = r#"{"title":"a \"b\"","data":{"z":"1","a":"\u00fc"}}"#;
        let content: Content = serde_json::from_str(stored).unwrap();
        assert_eq!(serde_json::to_string(&content).unwrap(), stored);
        assert_eq!(content.size(), 5 + r#"{"z":"1","a":"\u00fc"}"#.len());
    }

    #[test]
    fn a_recipient_is_a_short_list() {
        let user = Recipient {
            user: "ann".into(),
            device: None,
        };
        let device = Recipient {
            device: Some("phone".into()),
            ..user.clone()
        };
        let stored = r#"[["ann"],["ann","phone"]]"#;
        let recipients = vec![user, device];
        assert_eq!(serde_json::to_string(&recipients).unwrap(), stored);
        assert_eq!(
            serde_json::from_str::<Vec<Recipient>>(stored).unwrap(),
            recipients
        );
        for wrong in ["[]", r#"["a","b","c"]"#, "[1]"] {
            assert!(serde_json::from_str::<Recipient>(wrong).is_err());
        }
    }

    #[test]
    fn an_address_comes_back_from_its_columns() {
        let app = "shop".into();
        let mut hashes = Vec::new();
        for (address, details) in [
            (
                Address::Apns {
                    token: "80d3".into(),
                    environment: Environment::Production,
                },
                json!({ "environment": "production" }),
            ),
            (
                Address::Fcm {
                    id: "80d3".into(),
                    kind: FcmId::Fid,
                },
                json!({ "kind": "fid" }),
            ),
            (
                web_push("https://push.example:8443/80d3"),
                json!({
                    "p256dh": WEB_PUSH_KEYS.0,
                    "auth": WEB_PUSH_KEYS.1,
                    "vapid_key": VAPID_KEY.1,
                }),
            ),
        ] {
            let stored = address.details();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&stored).unwrap(),
                details
            );
            let read = Address::read(address.provider(), address.text(), &stored);
            assert_eq!(read, Ok(address.clone()));
            hashes.push(address.hash(&app));
            assert_ne!(address.hash(&app), address.hash(&"blog".into()));
        }
        assert_ne!(hashes[0], hashes[1]);
        assert!(Address::read(ProviderKind::Apns, "80d3", "{}").is_err());
        assert!(Address::read(ProviderKind::WebPush, "80d3", "{}").is_err());
    }

    #[test]
    fn an_origin_has_the_port_only_when_it_is_unusual() {
        let origin = |endpoint| Origin::of(endpoint).map(|origin| origin.0.to_string());
        assert_eq!(
            origin("https://Push.Example:443/a?b"),
            Some("https://push.example".to_owned())
        );
        assert_eq!(
            origin("https://push.example:8443/a"),
            Some("https://push.example:8443".to_owned())
        );
        assert_eq!(origin("mailto:a@b.example"), None);
        assert_eq!(origin("/a"), None);
    }

    #[test]
    fn not_every_origin_has_a_place_to_connect_to() {
        let authority = |endpoint| Origin::of(endpoint).unwrap().authority();
        for (endpoint, expected) in [
            ("https://push.example/a", "push.example"),
            ("https://push.example:8443/a", "push.example:8443"),
            ("https://[::1]:8443/a", "[::1]:8443"),
        ] {
            assert_eq!(authority(endpoint).unwrap().as_str(), expected);
        }
        for endpoint in ["http://push.example/a", "https://push{1}.example/a"] {
            assert_eq!(authority(endpoint), None, "{endpoint}");
        }
    }

    #[test]
    fn a_message_ends_as_its_deliveries_do() {
        use Status::{Accepted, Cancelled, Expired, Failed, Skipped};
        let accepted = (Accepted, None);
        let failed = |reason| (Failed, Some(reason));
        let expired = (Expired, Some(Reason::Expired));
        let cancelled = (Cancelled, Some(Reason::CancelledByRequest));
        let check = |deliveries: &[(Status, Option<Reason>)], expected| {
            assert_eq!(end_of(deliveries.iter().copied()), expected);
        };
        check(&[expired, accepted, failed(Reason::NoDevice)], accepted);
        check(&[failed(Reason::NoDevice); 2], failed(Reason::NoDevice));
        check(
            &[failed(Reason::NoDevice), failed(Reason::DeviceGone)],
            (Failed, None),
        );
        check(&[expired, expired], expired);
        check(&[expired, cancelled], (Skipped, None));
        check(
            &[expired, failed(Reason::NoAnswer)],
            failed(Reason::NoAnswer),
        );
        check(&[], (Skipped, None));
    }

    #[test]
    fn keeps_the_answer_of_the_provider_in_the_story() {
        let ended = Ended {
            user: "ann".into(),
            device: "phone".into(),
            provider: Some(ProviderKind::Apns),
            status: Status::Failed,
            reason: Some(Reason::AddressInvalid),
            tries: 1,
            finished_at: 7,
            took: Some(3),
            provider_id: None,
            story: Story::default(),
        };
        let stored = ended.answered("BadDeviceToken".into()).story.stored();
        assert_eq!(
            stored.unwrap(),
            r#"[["failed",7,"address_invalid",null,"BadDeviceToken"]]"#
        );
    }
}
