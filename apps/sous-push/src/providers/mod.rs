//! What each provider needs in a request, and what its answers mean. No module here opens a connection
//! or reads the database.

mod access;
pub mod activities;
mod alerts;
mod apns;
mod fcm;
mod firebase_topics;
mod harmonyos;
mod hms;
pub(crate) mod json;
mod ubuntu_touch;
mod web_push;
mod wns;

use std::{
    borrow::Cow, collections::HashMap, fmt::Debug, num::NonZeroU32, sync::Arc, time::Duration,
};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, header::RETRY_AFTER, uri::Authority};
use kitchen_webhooks::parse_retry_after;
use reqwest::{Response, Url};

use crate::{
    config::{ApnsConfig, App, Apps, Feature},
    message::{ActivityEvent, Address, Content, Device, Environment, MAX_LIFE, Message, Origin},
    model::{AppName, MessageId, Millis, Platform, ProviderKind, ReplaceId, Urgency, timestamp},
    reason::{Reason, Refusal},
    shutdown::Shutdown,
    story::Words,
    telemetry::Metrics,
    tracking::TOKEN_LEN,
    transport::{Answer, Connector, PushRequest, SendError, Target},
};

use json::{push_bool, push_field, push_name, push_string};

pub use access::{Access, AccessState, AccessTokens};
pub use activities::ChannelError;
pub use alerts::{AlertChange, AlertWindow, AnswerCounts};
pub use firebase_topics::{DeviceTopics, FirebaseTopics, TopicsError};
pub use web_push::{has_fixed_host, is_known_service};
pub use wns::is_wns_origin;

/// No wait for a provider is longer, apart from the random part, unless the provider asks for it.
const MAX_BACKOFF: Duration = Duration::from_hours(1);

/// Every provider takes texts and data of this size, with room for all that is added to them.
const ALWAYS_FITS: usize = 2500;

/// One provider with one set of credentials of one app.
pub trait Provider: Send + Sync + 'static {
    fn kind(&self) -> ProviderKind;

    /// Everything that devices of the same variant share. Called once for each message and variant.
    fn prepare(
        &self,
        content: &Content,
        about: &About<'_>,
        variant: Variant,
    ) -> Result<Prepared, Refusal>;

    /// The headers and the body of the requests that go out at this time, without what only one device
    /// has, and before the body is encrypted. A preview shows it.
    fn shared(&self, prepared: &Prepared, _now: Millis) -> (HeaderMap, Bytes) {
        (prepared.headers.clone(), prepared.body.clone())
    }

    /// The request for one device. It adds what [`Self::shared`] leaves out. It joins prepared parts
    /// and never waits. Called on the task of the connection.
    fn request(
        &self,
        prepared: &Prepared,
        personal: &Personal<'_>,
        device: &Device,
        access: &Access,
        now: Millis,
    ) -> Result<PushRequest, Refusal>;

    /// What an answer means. `last_accepted` is when the target accepted a message last on this node.
    /// It is pure, so that a table can test it.
    fn outcome(
        &self,
        answer: &Answer,
        device: &Device,
        last_accepted: Option<Millis>,
        now: Millis,
    ) -> Outcome;

    /// Where the requests for a device go: a fixed host, or the origin of its endpoint.
    fn target(&self, device: &Device) -> Result<TargetKey, Refusal>;

    /// How to connect to a target that [`Self::target`] named.
    fn connection_to(&self, key: &TargetKey) -> Target;

    /// The messages that the configuration allows in this time, for the whole target. `None` is no
    /// limit.
    fn limit(&self) -> Option<(NonZeroU32, Duration)> {
        None
    }
}

/// What a request needs to know of its message besides the content.
#[derive(Clone, Copy, Debug)]
pub struct About<'a> {
    pub id: MessageId,
    pub replace_id: ReplaceId,
    pub urgency: Urgency,
    pub category: Option<&'a str>,
    pub expires_at: Millis,
}

impl<'a> From<&'a Message> for About<'a> {
    fn from(message: &'a Message) -> Self {
        Self {
            id: message.id,
            replace_id: message.replaces(),
            urgency: message.urgency,
            category: message.category.as_deref(),
            expires_at: message.expires_at,
        }
    }
}

/// What makes the prepared parts of two devices differ.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Variant {
    pub platform: Platform,
    pub language: Option<Box<str>>,
    pub grouped: Option<u32>,
    pub is_sealed: bool,
}

impl Variant {
    pub fn plain(platform: Platform) -> Self {
        Self {
            platform,
            language: None,
            grouped: None,
            is_sealed: false,
        }
    }
}

/// Per-device additions placed inside `sous_push`, or a Live Activity push token. Empty for almost
/// every message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Personal<'a> {
    pub track: Option<&'a str>,
    pub clears: &'a [ReplaceId],
    /// Live Activity start or update token for this device (APNs `/3/device/<token>` and FCM
    /// `apns.live_activity_token`).
    pub activity_token: Option<&'a str>,
    /// RFC 8291 base64url ciphertext (server-sealed) or opaque backend-sealed value placed inside
    /// `sous_push.sealed`.
    pub sealed: Option<&'a str>,
}

impl Personal<'_> {
    pub fn is_empty(&self) -> bool {
        self.track.is_none() && self.clears.is_empty() && self.sealed.is_none()
    }

    /// Inserts personal fields into `body` at `insert_at` (before the closing `}` of `sous_push`).
    /// When empty, clones `body` without copying its bytes. Allocates a single buffer when non-empty.
    pub fn write(&self, body: &Bytes, insert_at: usize, is_escaped: bool) -> Bytes {
        if self.is_empty() {
            return body.clone();
        }
        use base64::Engine as _;
        let track_cap = self.track.map_or(0, |track| 16 + track.len());
        let sealed_cap = self.sealed.map_or(0, |sealed| 18 + sealed.len());
        let clears_cap = if self.clears.is_empty() {
            0
        } else {
            16 + self.clears.len() * 28
        };
        let mut out = Vec::with_capacity(body.len() + track_cap + sealed_cap + clears_cap);
        out.extend_from_slice(&body[..insert_at]);
        let quote: &[u8] = if is_escaped { br#"\""# } else { b"\"" };
        if let Some(sealed) = self.sealed {
            out.push(b',');
            out.extend_from_slice(quote);
            out.extend_from_slice(b"sealed");
            out.extend_from_slice(quote);
            out.push(b':');
            out.extend_from_slice(quote);
            push_personal_text(&mut out, sealed, is_escaped);
            out.extend_from_slice(quote);
        }
        if let Some(track) = self.track {
            out.push(b',');
            out.extend_from_slice(quote);
            out.extend_from_slice(b"token");
            out.extend_from_slice(quote);
            out.push(b':');
            out.extend_from_slice(quote);
            push_personal_text(&mut out, track, is_escaped);
            out.extend_from_slice(quote);
        }
        if !self.clears.is_empty() {
            out.push(b',');
            out.extend_from_slice(quote);
            out.extend_from_slice(b"clear");
            out.extend_from_slice(quote);
            out.extend_from_slice(b":[");
            for (index, id) in self.clears.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(quote);
                let mut buf = [0u8; 22];
                let len = base64::prelude::BASE64_URL_SAFE_NO_PAD
                    .encode_slice(id.0, &mut buf)
                    .expect("16 bytes encode to 22 base64url bytes");
                out.extend_from_slice(&buf[..len]);
                out.extend_from_slice(quote);
            }
            out.push(b']');
        }
        out.extend_from_slice(&body[insert_at..]);
        out.into()
    }
}

/// Appends JSON-string text into `out`, double-escaping quotes/backslashes when nested inside an
/// escaped JSON string (FCM `data.sous_push`).
fn push_personal_text(out: &mut Vec<u8>, text: &str, is_escaped: bool) {
    if text.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\') {
        out.extend_from_slice(text.as_bytes());
        return;
    }
    let mut quoted = Vec::with_capacity(text.len() + 8);
    push_string(&mut quoted, text);
    let inner = &quoted[1..quoted.len() - 1];
    if is_escaped {
        for &byte in inner {
            if byte == b'"' || byte == b'\\' {
                out.push(b'\\');
            }
            out.push(byte);
        }
    } else {
        out.extend_from_slice(inner);
    }
}

/// The shared part of the requests for one message, provider and variant.
#[derive(Clone)]
pub struct Prepared {
    pub id: MessageId,
    pub expires_at: Millis,
    /// The whole body, or the part of it that is the same for all devices.
    pub body: Bytes,
    /// Byte offset inside `body` where [`Personal::write`] splices per-device fields.
    pub insert_at: usize,
    /// Those that are the same for all devices.
    pub headers: HeaderMap,
    /// In bytes, as the provider counts them.
    pub size: usize,
    pub limit: usize,
    /// Plaintext JSON payload prepared once per variant for server-side RFC 8291 sealing in
    /// [`Provider::request`]. `None` for unencrypted or backend-sealed messages.
    pub sealed_plain: Option<Bytes>,
}

impl Prepared {
    pub fn is_sealed(&self) -> bool {
        self.sealed_plain.is_some()
    }
}

/// One provider with one set of credentials and one host. Connections, limits and pauses belong to it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TargetKey {
    pub app: AppName,
    pub provider: ProviderKind,
    /// `production` or `sandbox` for Apple, the origin of a push service, and empty for the others.
    pub scope: Arc<str>,
}

/// What an answer, or the lack of one, means for a delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Accepted {
        provider_id: Option<Box<str>>,
    },
    /// The provider did not look at it, so it goes out again at once and is not a try.
    Again {
        reason: Reason,
    },
    Later {
        wait: Backoff,
        reason: Reason,
        scope: Scope,
        answer: Option<Words>,
    },
    /// The address does not exist any more. `valid_until` is the time of Apple, after which a
    /// registration counts as newer.
    DeviceGone {
        valid_until: Option<Millis>,
        answer: Words,
    },
    Failed {
        reason: Reason,
        answer: Option<Words>,
        /// Whether it is a sign of wrong credentials or a wrong environment. See [`AlertWindow`].
        counts_as_invalid: bool,
    },
    /// The credentials of the target have a problem, so it is paused.
    Refused {
        reason: Reason,
        answer: Words,
        /// Whether a new access token may help.
        needs_new_token: bool,
    },
}

/// Short forms for the tables of answers.
impl Outcome {
    fn failed(reason: Reason, answer: Words) -> Self {
        Self::Failed {
            reason,
            answer: Some(answer),
            counts_as_invalid: false,
        }
    }

    /// Failed with a sign of wrong credentials or a wrong environment.
    fn invalid(reason: Reason, answer: Words) -> Self {
        Self::Failed {
            reason,
            answer: Some(answer),
            counts_as_invalid: true,
        }
    }

    fn gone(answer: Words) -> Self {
        Self::DeviceGone {
            valid_until: None,
            answer,
        }
    }

    fn refused(reason: Reason, answer: Words) -> Self {
        Self::Refused {
            reason,
            answer,
            needs_new_token: false,
        }
    }

    fn later(wait: Backoff, reason: Reason, scope: Scope, answer: Words) -> Self {
        Self::Later {
            wait,
            reason,
            scope,
            answer: Some(answer),
        }
    }

    /// For a provider that is not available. The time that it names is for all requests. Without one,
    /// others may still get through.
    fn unavailable(answer: &Answer, words: Words, now: Millis) -> Self {
        let asked = retry_after(&answer.headers, now).filter(|asked| !asked.is_zero());
        let (first, scope) = match asked {
            Some(asked) => (asked, Scope::Target),
            None => (Duration::from_secs(10), Scope::Delivery),
        };
        let wait = Backoff {
            at_least: asked,
            ..Backoff::doubling(first)
        };
        Self::later(wait, Reason::ProviderUnavailable, scope, words)
    }
}

/// Who has to wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Delivery,
    /// Everything for this device.
    Device,
    /// Everything for the target.
    Target,
}

/// How long to wait before the next try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    pub first: Duration,
    pub is_doubling: bool,
    /// The wait that the provider asked for.
    pub at_least: Option<Duration>,
}

impl Backoff {
    pub const fn doubling(first: Duration) -> Self {
        Self {
            first,
            is_doubling: true,
            at_least: None,
        }
    }

    const fn fixed(first: Duration) -> Self {
        Self {
            is_doubling: false,
            ..Self::doubling(first)
        }
    }

    /// Waits as long as `Retry-After` of the answer asks, when that is longer.
    fn as_asked(self, answer: &Answer, now: Millis) -> Self {
        Self {
            at_least: retry_after(&answer.headers, now),
            ..self
        }
    }

    /// The wait after this many tries that failed.
    pub fn after(self, tries: u32) -> Duration {
        let doubled = if self.is_doubling {
            let factor = 1_u32.checked_shl(tries.saturating_sub(1));
            self.first.saturating_mul(factor.unwrap_or(u32::MAX))
        } else {
            self.first
        };
        // A time that varies, so that those who failed together do not try again together. It is only
        // added, because the first wait can be the minimum of the provider.
        let wait = doubled
            .min(MAX_BACKOFF)
            .mul_f64(1.0 + 0.2 * fastrand::f64());
        wait.max(self.at_least.unwrap_or_default())
    }
}

/// What it means that a request has no answer.
pub fn outcome_of_error(error: SendError) -> Outcome {
    let later = |first, reason, scope| Outcome::Later {
        wait: Backoff::doubling(Duration::from_secs(first)),
        reason,
        scope,
        answer: None,
    };
    let failed = |reason| Outcome::Failed {
        reason,
        answer: None,
        counts_as_invalid: false,
    };
    match error {
        SendError::Refused(refusal) => failed(refusal.reason),
        SendError::NotProcessed => Outcome::Again {
            reason: Reason::ConnectionClosed,
        },
        SendError::NoAnswer => later(10, Reason::NoAnswer, Scope::Delivery),
        SendError::Unreachable(_) => later(1, Reason::ProviderUnreachable, Scope::Target),
        SendError::Blocked => failed(Reason::EndpointBlocked),
    }
}

/// A message that a provider would not take. The API answers with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge {
    pub provider: ProviderKind,
    pub size: usize,
    pub limit: usize,
}

/// The providers of all apps, and their access tokens.
pub struct Providers {
    apps: HashMap<AppName, Vec<Arc<dyn Provider>>>,
    /// Apps with `[<app>.encryption]` enabled, mapped to the language key of their longest
    /// `neutral_text` (for worst-case sealed payload size checks).
    encrypted_apps: HashMap<AppName, Option<Box<str>>>,
    access: AccessTokens,
    http: reqwest::Client,
    connector: Connector,
}

impl Providers {
    pub fn new(apps: &Apps, http: reqwest::Client, connector: Connector, metrics: Metrics) -> Self {
        let providers = apps.iter().map(|(name, app)| (name.clone(), all_of(app)));
        let encrypted_apps = apps
            .iter()
            .filter_map(|(name, app)| {
                let encryption = app.encryption.as_ref()?;
                let longest = encryption
                    .neutral_text
                    .iter()
                    .max_by_key(|(_, text)| text.len())
                    .map(|(lang, _)| lang.clone());
                Some((name.clone(), longest))
            })
            .collect();
        Self {
            apps: providers.collect(),
            encrypted_apps,
            access: AccessTokens::new(apps, http.clone(), metrics),
            http,
            connector,
        }
    }

    /// Creates a Live Activity broadcast channel at Apple's channel management host.
    pub async fn create_activity_channel(
        &self,
        config: &ApnsConfig,
        environment: Environment,
        stores: u8,
    ) -> Result<Box<str>, ChannelError> {
        activities::create_channel(&self.connector, config, environment, stores).await
    }

    /// Deletes a Live Activity broadcast channel at Apple's channel management host.
    pub async fn delete_activity_channel(
        &self,
        config: &ApnsConfig,
        environment: Environment,
        channel_id: &str,
    ) -> Result<(), ChannelError> {
        activities::delete_channel(&self.connector, config, environment, channel_id).await
    }

    /// Fails for an app or a provider that is not in the configuration.
    pub fn get(&self, app: &AppName, kind: ProviderKind) -> Result<&Arc<dyn Provider>, Reason> {
        let providers = self.apps.get(app).ok_or(Reason::AppNotConfigured)?;
        let provider = providers.iter().find(|provider| provider.kind() == kind);
        provider.ok_or(Reason::ProviderNotConfigured)
    }

    /// Those that an app has. Empty for an app that is not in the configuration.
    pub fn enabled(&self, app: &AppName) -> &[Arc<dyn Provider>] {
        self.apps.get(app).map_or(&[], Vec::as_slice)
    }

    /// Whether every provider of the app takes this message. Small unencrypted messages are not
    /// prepared for that; encrypted and backend-sealed messages are always checked with their full
    /// RFC 8291 + base64url + outer wrapper overhead.
    pub fn check_size(&self, message: &Message) -> Result<(), TooLarge> {
        let encrypted_lang = self.encrypted_apps.get(&message.app);
        let is_encrypted = encrypted_lang.is_some();
        let is_backend_sealed = message.content.is_backend_sealed();
        let activity = message
            .content
            .extras
            .as_deref()
            .and_then(|extras| extras.activity.as_ref());
        let is_encryptable =
            !message.content.is_silent() && activity.is_none() && !message.is_confirmation();
        let check_sealed = is_backend_sealed || (is_encrypted && is_encryptable);

        if !check_sealed {
            let has_small_limit = self
                .enabled(&message.app)
                .iter()
                .any(|provider| provider.kind() == ProviderKind::UbuntuTouch);
            let skip_under = if has_small_limit { 1200 } else { ALWAYS_FITS };
            if largest_size(message) <= skip_under {
                return Ok(());
            }
        }
        let about = About::from(message);
        let mut languages: Vec<Option<Box<str>>> = match message.content.extras.as_deref() {
            Some(extras) if !extras.translations.is_empty() => extras
                .translations
                .keys()
                .map(|lang| Some(lang.clone()))
                .collect(),
            _ => vec![None],
        };
        if check_sealed && let Some(Some(longest_neutral)) = encrypted_lang {
            if languages.len() == 1 && languages[0].is_none() {
                languages[0] = Some(longest_neutral.clone());
            } else if !languages
                .iter()
                .any(|lang| lang.as_deref() == Some(&**longest_neutral))
            {
                languages.push(Some(longest_neutral.clone()));
            }
        }
        let is_broadcast =
            activity.is_some_and(|a| a.event != ActivityEvent::Start && a.channel.is_some());
        for provider in self.enabled(&message.app) {
            if activity.is_some() {
                match provider.kind() {
                    ProviderKind::Apns => {}
                    ProviderKind::Fcm if !is_broadcast => {}
                    _ => continue,
                }
            }
            let is_sealed = if is_backend_sealed {
                true
            } else if is_encrypted && is_encryptable {
                !matches!(provider.kind(), ProviderKind::WebPush | ProviderKind::Wns)
            } else {
                false
            };
            for &platform in provider.kind().platforms() {
                if activity.is_some() && !matches!(platform, Platform::Ios | Platform::Macos) {
                    continue;
                }
                for language in &languages {
                    let variant = Variant {
                        platform,
                        language: language.clone(),
                        grouped: None,
                        is_sealed,
                    };
                    let prepared = provider.prepare(&message.content, &about, variant);
                    let size = prepared.err().and_then(|refusal| refusal.size);
                    if let Some((size, limit)) = size {
                        return Err(TooLarge {
                            provider: provider.kind(),
                            size,
                            limit,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    pub fn access(&self) -> &AccessTokens {
        &self.access
    }

    /// Reads topics from the Firebase project of an app. `None` when it has none.
    pub fn firebase_topics<'a>(&'a self, app: &'a App) -> Option<FirebaseTopics<'a>> {
        Some(FirebaseTopics {
            http: &self.http,
            access: &self.access,
            config: app.fcm.as_ref()?,
            target: fcm::target_key(app),
        })
    }

    /// Renews the access tokens that are used, until `shutdown.stop`.
    pub async fn run(self: Arc<Self>, shutdown: Shutdown) {
        self.access.renew(&shutdown).await;
    }
}

fn all_of(app: &App) -> Vec<Arc<dyn Provider>> {
    let mut providers: Vec<Arc<dyn Provider>> = Vec::new();
    if let Some(config) = &app.apns {
        providers.push(Arc::new(apns::Apns::new(app, config)));
    }
    if let Some(config) = &app.fcm {
        providers.push(Arc::new(fcm::Fcm::new(app, config)));
    }
    if let Some(config) = &app.web_push {
        providers.push(Arc::new(web_push::WebPush::new(app, config)));
    }
    if let Some(config) = &app.hms {
        providers.push(Arc::new(hms::Hms::new(app, config)));
    }
    if let Some(config) = &app.harmonyos {
        providers.push(Arc::new(harmonyos::Harmonyos::new(app, config)));
    }
    if let Some(config) = &app.ubuntu_touch {
        providers.push(Arc::new(ubuntu_touch::UbuntuTouch::new(app, config)));
    }
    if let Some(config) = &app.wns {
        providers.push(Arc::new(wns::Wns::new(app, config)));
    }
    if app.direct.is_some() {
        providers.push(Arc::new(crate::socket::protocol::SocketProvider::new(app)));
    }
    providers
}

/// The texts and the data of a message, with the escapes that JSON may need.
fn largest_size(message: &Message) -> usize {
    let escaped_len = |text: &str| {
        let needs_escape = |byte: &u8| matches!(byte, ..0x20 | b'"' | b'\\');
        let escapes = text.bytes().filter(needs_escape).count();
        text.len() + escapes * r"\u0000".len()
    };
    let content = &message.content;
    let base: usize = [
        &content.title,
        &content.subtitle,
        &content.text,
        &content.link,
        &message.category,
    ]
    .into_iter()
    .flatten()
    .map(|text| escaped_len(text))
    .sum();
    let extras = content.extras.as_deref().map_or(0, |extras| {
        let longest_translation = extras
            .translations
            .values()
            .map(|texts| {
                [&texts.title, &texts.subtitle, &texts.text]
                    .into_iter()
                    .flatten()
                    .map(|text| escaped_len(text))
                    .sum::<usize>()
            })
            .max()
            .unwrap_or(0);
        let rich = [&extras.image, &extras.sound]
            .into_iter()
            .flatten()
            .map(|text| escaped_len(text) + 32)
            .sum::<usize>();
        let actions: usize = extras
            .actions
            .iter()
            .map(|action| {
                escaped_len(&action.id)
                    + escaped_len(&action.title)
                    + action.link.as_deref().map_or(0, escaped_len)
                    + 48
            })
            .sum();
        let clear = extras.clear.len() * 26;
        let activity = extras.activity.as_ref().map_or(0, |activity| {
            escaped_len(&activity.kind)
                + activity.channel.as_deref().map_or(0, escaped_len)
                + activity
                    .attributes
                    .as_ref()
                    .map_or(0, |value| value.get().len())
                + activity.state.get().len()
                + 160
        });
        let sealed = extras
            .sealed
            .values()
            .map(|blob| escaped_len(blob))
            .max()
            .unwrap_or(0);
        longest_translation + rich + actions + clear + activity + sealed
    });
    let data = content.data.as_ref().map_or(0, |data| data.get().len());
    data + base + extras
}

fn address_of(device: &Device) -> Result<&Address, Refusal> {
    device.address.as_ref().ok_or(Reason::DeviceRemoved.into())
}

pub(crate) fn check_limit(size: usize, limit: usize) -> Result<(), Refusal> {
    if size > limit {
        return Err(Refusal {
            reason: Reason::PayloadTooLarge,
            size: Some((size, limit)),
        });
    }
    Ok(())
}

/// The text below the title, for platforms that show no subtitle.
fn text_with_subtitle_of<'a>(
    subtitle: Option<&'a str>,
    text: Option<&'a str>,
) -> Option<Cow<'a, str>> {
    match (subtitle, text) {
        (Some(subtitle), Some(text)) => Some(Cow::Owned(format!("{subtitle}\n{text}"))),
        (subtitle, text) => subtitle.or(text).map(Cow::Borrowed),
    }
}

/// What the optional features of an app need in all its notifications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Needed {
    /// The bytes of the tracking token that [`Personal::write`] adds.
    pub(crate) token_len: usize,
    /// Whether code of the app has to see a notification before it is shown.
    pub(crate) runs_code: bool,
}

impl Needed {
    pub(crate) fn of(app: &App) -> Self {
        const FIELD: &str = r#","token":""#;
        let has_tracking = app.is_on(Feature::Tracking);
        Self {
            token_len: if has_tracking {
                FIELD.len() + TOKEN_LEN + 1
            } else {
                0
            },
            // Only such code can take a notification away that was read elsewhere.
            runs_code: has_tracking || app.is_on(Feature::ClearEverywhere),
        }
    }
}

/// Configured `[<app>.encryption].neutral_text` fallback strings plus optional fallback language.
#[derive(Clone, Default)]
pub(crate) struct NeutralText {
    texts: std::collections::BTreeMap<Box<str>, Box<str>>,
    fallback_language: Option<Box<str>>,
}

impl NeutralText {
    pub(crate) fn from_app(app: &App) -> Self {
        let texts = app
            .encryption
            .as_ref()
            .map(|encryption| encryption.neutral_text.clone())
            .unwrap_or_default();
        let fallback_language = app
            .templates
            .as_ref()
            .map(|templates| templates.fallback_language.clone());
        Self {
            texts,
            fallback_language,
        }
    }

    pub(crate) fn text(&self, language: Option<&str>) -> &str {
        crate::sealing::resolve_localized(&self.texts, language, self.fallback_language.as_deref())
            .unwrap_or("New message")
    }
}

/// Configured `[<app>.grouping].text` templates plus optional fallback language, used by providers
/// when rendering `Variant.grouped = Some(count)`.
#[derive(Clone, Default)]
pub(crate) struct GroupedText {
    texts: std::collections::BTreeMap<Box<str>, Box<str>>,
    fallback_language: Option<Box<str>>,
}

impl GroupedText {
    pub(crate) fn from_app(app: &App) -> Self {
        let texts = app
            .grouping
            .as_ref()
            .map(|grouping| grouping.text.clone())
            .unwrap_or_default();
        let fallback_language = app
            .templates
            .as_ref()
            .map(|templates| templates.fallback_language.clone());
        Self {
            texts,
            fallback_language,
        }
    }

    pub(crate) fn render(&self, language: Option<&str>, count: u32) -> String {
        crate::rules::grouping::render_text(
            &self.texts,
            language,
            self.fallback_language.as_deref(),
            count,
        )
    }
}

/// Appends what the app learns about a message besides its content. Returns the byte offset of the
/// closing `}`, where [`Personal::write`] splices per-device fields.
pub(crate) fn push_sous_push(
    buffer: &mut Vec<u8>,
    id: MessageId,
    link: Option<&str>,
    extras: Option<&crate::message::Extras>,
    include_image: bool,
    include_actions: bool,
    include_silent: bool,
) -> usize {
    buffer.push(b'{');
    push_field(buffer, "id", &id.to_string());
    if let Some(link) = link {
        push_field(buffer, "link", link);
    }
    if let Some(extras) = extras {
        if include_silent && extras.is_silent {
            push_bool(buffer, "silent", true);
        }
        if include_image && let Some(image) = &extras.image {
            push_field(buffer, "image", image);
        }
        if include_actions && !extras.actions.is_empty() {
            push_name(buffer, "actions");
            buffer.push(b'[');
            for (index, action) in extras.actions.iter().enumerate() {
                if index > 0 {
                    buffer.push(b',');
                }
                buffer.push(b'{');
                push_field(buffer, "id", &action.id);
                push_field(buffer, "title", &action.title);
                if let Some(action_link) = &action.link {
                    push_field(buffer, "link", action_link);
                }
                buffer.push(b'}');
            }
            buffer.push(b']');
        }
        if !extras.clear.is_empty() {
            push_name(buffer, "clear");
            buffer.push(b'[');
            for (index, clear_id) in extras.clear.iter().enumerate() {
                if index > 0 {
                    buffer.push(b',');
                }
                push_string(buffer, &clear_id.text());
            }
            buffer.push(b']');
        }
        if let Some(code) = &extras.confirm {
            push_field(buffer, "confirm", code);
        }
    }
    let insert_at = buffer.len();
    buffer.push(b'}');
    insert_at
}

/// How long a provider may keep a message, in whole seconds.
fn seconds_left(expires_at: Millis, now: Millis) -> i64 {
    ((expires_at - now) / 1000).clamp(0, MAX_LIFE.as_secs().cast_signed())
}

/// Text that is known to have only characters which a header may have.
fn header(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).expect("plain ASCII")
}

/// Keeps a value that few requests share out of the header table of the connection, where it would
/// push out those that all requests share. Such a value also stays out of the logs.
fn unshared(mut value: HeaderValue) -> HeaderValue {
    value.set_sensitive(true);
    value
}

/// Host and port of a provider in the configuration.
fn authority(url: &Url) -> Authority {
    let authority = Origin::of(url.as_str()).and_then(|origin| origin.authority());
    authority.expect("the configuration refuses the others")
}

/// The wait that an answer asks for. No message lives longer than the longest one, and a time without
/// a limit could not be added to the current one.
pub fn retry_after(headers: &HeaderMap, now: Millis) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let wait = parse_retry_after(value, timestamp(now))?;
    Some(wait.min(MAX_LIFE))
}

/// Reads an answer until it ends or has this many bytes.
async fn read_start(response: &mut Response, max_bytes: usize) -> reqwest::Result<Vec<u8>> {
    let mut body = Vec::new();
    while body.len() < max_bytes
        && let Some(chunk) = response.chunk().await?
    {
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The word of the documentation that an answer has. Never other text of it.
fn documented(words: &[&'static str], text: &str) -> Option<&'static str> {
    words.iter().copied().find(|word| *word == text)
}

/// The word when Apple documents it.
pub fn word_of_apple(text: &str) -> Option<&'static str> {
    documented(apns::WORDS, text)
}

/// A documented word, or the status of an answer without one.
fn words_of(word: Option<&'static str>, answer: &Answer) -> Words {
    word.map_or_else(|| status_words(answer), Cow::Borrowed)
}

/// `status 507`, for an answer without a word of the documentation.
pub fn status_words(answer: &Answer) -> Words {
    Cow::Owned(format!("status {}", answer.status.as_u16()))
}

#[cfg(test)]
pub mod testing {
    //! A provider for the tests of the dispatcher, which needs neither keys nor a network, and what the
    //! tests of the real providers share.

    use serde_json::{Value, json};

    use super::*;
    use crate::{
        message::decode_key,
        testing::VAPID_KEY,
        transport::{Alpn, ConnectionLimits},
    };

    pub fn test_connector() -> Connector {
        let tls = crate::transport::TlsConfig::new(&[]).expect("default TLS");
        Connector::new(
            tls,
            crate::transport::AddressPolicy::default(),
            Arc::new(crate::transport::SystemDns),
        )
    }

    impl Providers {
        /// These providers for one app. Every target has access.
        pub fn fake(app: &str, providers: Vec<Arc<dyn Provider>>) -> Self {
            Self {
                apps: [(app.into(), providers)].into(),
                encrypted_apps: HashMap::new(),
                access: AccessTokens::always_ready(),
                http: reqwest::Client::new(),
                connector: test_connector(),
            }
        }

        pub fn and(mut self, app: &str, providers: Vec<Arc<dyn Provider>>) -> Self {
            self.apps.insert(app.into(), providers);
            self
        }
    }

    /// Checks that a preview shows all of a request but what only one device has. `body` is what the
    /// device reads.
    pub fn assert_previewed(
        provider: &impl Provider,
        prepared: &Prepared,
        now: Millis,
        request: &PushRequest,
        body: &[u8],
    ) {
        let (headers, shared) = provider.shared(prepared, now);
        let mut expected = request.headers.clone();
        for name in [
            "authorization",
            "content-length",
            "apns-id",
            "apns-request-id",
            "apns-channel-id",
        ] {
            expected.remove(name);
        }
        assert_eq!(headers, expected);
        let read = |body: &[u8]| serde_json::from_slice::<Value>(body).unwrap();
        let mut expected = read(body);
        if let Some(Value::Object(message)) = expected.get_mut("message") {
            message.retain(|name, _| !["token", "fid"].contains(&&**name));
            if let Some(Value::Object(apns)) = message.get_mut("apns") {
                apns.remove("live_activity_token");
            }
        }
        if let Some(root) = expected.as_object_mut() {
            root.remove("target");
            root.remove("token");
        }
        assert_eq!(read(&shared), expected);
    }

    /// Sends to `/<address>`. The status of an answer decides the outcome: 200 accepted, 410 gone, 400
    /// failed, 403 refused, 423 later for the device, 429 later for the target, and everything else later:
    /// for the delivery, or for the target when the answer names a time.
    pub struct FakeProvider {
        pub app: AppName,
        pub kind: ProviderKind,
        pub limit: Option<(NonZeroU32, Duration)>,
        /// Larger content is refused.
        pub max_size: usize,
    }

    impl FakeProvider {
        pub fn new(app: &str, kind: ProviderKind) -> Self {
            Self {
                app: app.into(),
                kind,
                limit: None,
                max_size: 4096,
            }
        }
    }

    impl Provider for FakeProvider {
        fn kind(&self) -> ProviderKind {
            self.kind
        }

        fn prepare(
            &self,
            content: &Content,
            about: &About<'_>,
            variant: Variant,
        ) -> Result<Prepared, Refusal> {
            let size = content.size();
            if size > self.max_size {
                return Err(Refusal {
                    reason: Reason::PayloadTooLarge,
                    size: Some((size, self.max_size)),
                });
            }
            let body = match variant.grouped {
                Some(count) => json!({
                    "id": about.id,
                    "platform": variant.platform,
                    "content": content,
                    "grouped": count,
                    "language": variant.language,
                }),
                None => json!({ "id": about.id, "platform": variant.platform, "content": content }),
            };
            let body = body.to_string();
            Ok(Prepared {
                id: about.id,
                expires_at: about.expires_at,
                insert_at: body.len() - 1,
                body: body.into(),
                headers: HeaderMap::new(),
                size,
                limit: self.max_size,
                sealed_plain: None,
            })
        }

        fn request(
            &self,
            prepared: &Prepared,
            personal: &Personal<'_>,
            device: &Device,
            access: &Access,
            _: Millis,
        ) -> Result<PushRequest, Refusal> {
            let address = device.address.as_ref().ok_or(Reason::DeviceRemoved)?;
            let mut headers = prepared.headers.clone();
            headers.insert(http::header::AUTHORIZATION, access.authorization.clone());
            let address = address.text().trim_start_matches("https://");
            Ok(PushRequest {
                path: format!("/{address}").parse().unwrap(),
                headers,
                body: personal.write(&prepared.body, prepared.insert_at, false),
            })
        }

        fn outcome(&self, answer: &Answer, _: &Device, _: Option<Millis>, now: Millis) -> Outcome {
            let words = status_words(answer);
            match answer.status.as_u16() {
                200 => Outcome::Accepted { provider_id: None },
                400 => Outcome::Failed {
                    reason: Reason::AddressInvalid,
                    answer: Some(words),
                    counts_as_invalid: true,
                },
                403 => Outcome::Refused {
                    reason: Reason::CredentialsRefused,
                    answer: words,
                    needs_new_token: false,
                },
                410 => Outcome::DeviceGone {
                    valid_until: None,
                    answer: words,
                },
                status @ (423 | 429) => {
                    let wait = Backoff::doubling(Duration::from_secs(10));
                    let (reason, scope) = if status == 423 {
                        (Reason::DeviceThrottled, Scope::Device)
                    } else {
                        (Reason::ProviderThrottled, Scope::Target)
                    };
                    Outcome::later(wait, reason, scope, words)
                }
                _ => Outcome::unavailable(answer, words, now),
            }
        }

        fn target(&self, _: &Device) -> Result<TargetKey, Refusal> {
            Ok(TargetKey {
                app: self.app.clone(),
                provider: self.kind,
                scope: "".into(),
            })
        }

        fn connection_to(&self, key: &TargetKey) -> Target {
            Target {
                key: key.clone(),
                authority: "push.example".parse().unwrap(),
                alpn: Alpn::H2,
                is_from_device: false,
                is_known_server: false,
                limits: ConnectionLimits {
                    max_connections: 1,
                    starts_with_one: false,
                },
            }
        }

        fn limit(&self) -> Option<(NonZeroU32, Duration)> {
            self.limit
        }
    }

    pub fn access() -> Access {
        Access {
            authorization: HeaderValue::from_static("Bearer fake"),
            of_vapid_keys: vec![(
                decode_key(Some(VAPID_KEY.1)).unwrap(),
                HeaderValue::from_static("vapid fake"),
            )],
            valid_until: Millis::MAX,
        }
    }

    /// The start of 2027, when the message of [`about`] was created.
    pub const CREATED_AT: Millis = 1_798_761_600_000;

    /// An urgent message with a category and a replace key, which lives for an hour.
    pub fn about() -> About<'static> {
        About {
            id: "msg_01a2ce8bd40070008000000000000001".parse().unwrap(),
            replace_id: ReplaceId::of(&"shop".into(), "order-1042"),
            urgency: Urgency::Urgent,
            category: Some("orders"),
            expires_at: CREATED_AT + 3_600_000,
        }
    }

    pub fn content(content: Value) -> Content {
        serde_json::from_str(&content.to_string()).unwrap()
    }

    pub fn answer(
        status: u16,
        headers: &[(&'static str, &str)],
        body: impl Into<String>,
    ) -> Answer {
        let headers = headers.iter().map(|(name, value)| {
            let value = HeaderValue::from_str(value).unwrap();
            (http::HeaderName::from_static(name), value)
        });
        Answer {
            status: status.try_into().unwrap(),
            headers: headers.collect(),
            body: body.into().into(),
        }
    }

    /// The path and the headers of a request in one line each, with the headers in alphabetical order.
    pub fn head_of(request: &PushRequest) -> Vec<String> {
        let headers = request.headers.iter().map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes());
            format!("{name}: {value}")
        });
        let mut lines: Vec<_> = headers.collect();
        lines.sort();
        lines.insert(0, format!("POST {}", request.path));
        lines
    }

    /// Checks that no word of these bodies gets into an outcome, whatever the status is.
    pub fn assert_hides(provider: &dyn Provider, device: &Device, secret: &str, bodies: &[String]) {
        for status in 200..=599 {
            for body in bodies {
                assert!(body.contains(secret));
                let headers = [("retry-after", secret), ("x-wns-error-description", secret)];
                let answer = answer(status, &headers, body);
                let outcome = provider.outcome(&answer, device, None, CREATED_AT);
                assert!(!format!("{outcome:?}").contains(secret), "{status} {body}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        config::{ClearEverywhereConfig, TrackingConfig},
        testing::APP,
    };

    #[test]
    fn a_wait_doubles_until_an_hour() {
        let backoff = Backoff::doubling(Duration::from_secs(10));
        for (tries, seconds) in [(0, 10), (1, 10), (2, 20), (5, 160), (10, 3600), (99, 3600)] {
            let wait = backoff.after(tries).as_secs_f64() / f64::from(seconds);
            assert!((1.0..=1.2).contains(&wait), "{tries}: {wait}");
        }
    }

    #[test]
    fn a_random_wait_is_never_shorter_than_the_minimum_of_a_provider() {
        let minimum = Duration::from_mins(15);
        let waits: Vec<_> = (0..1_000)
            .map(|_| Backoff::fixed(minimum).after(9))
            .collect();
        assert!(waits.iter().all(|wait| *wait >= minimum));
        assert!(waits.iter().all(|wait| *wait <= Duration::from_mins(18)));
        assert!(waits.iter().any(|wait| *wait >= Duration::from_mins(16)));
    }

    #[test]
    fn a_provider_can_only_make_a_wait_longer() {
        let asked = |seconds| Backoff {
            at_least: Some(Duration::from_secs(seconds)),
            ..Backoff::doubling(Duration::from_secs(10))
        };
        assert_eq!(asked(7200).after(1), Duration::from_hours(2));
        assert!(asked(1).after(1) >= Duration::from_secs(9));
    }

    #[test]
    fn reads_how_long_a_provider_asks_to_wait() {
        let day = Duration::from_hours(24);
        for (value, expected) in [
            ("120", Some(Duration::from_mins(2))),
            ("Sat, 02 Jan 2027 00:00:00 GMT", Some(day)),
            ("18446744073709551615", Some(28 * day)),
            ("Thu, 31 Dec 2026 00:00:00 GMT", None),
            ("soon", None),
        ] {
            let answer = testing::answer(503, &[("retry-after", value)], "");
            let wait = Backoff::fixed(day).as_asked(&answer, testing::CREATED_AT);
            assert_eq!(wait.at_least, expected, "{value}");
        }
    }

    #[test]
    fn only_a_request_that_nobody_saw_goes_out_again_at_once() {
        let again = Outcome::Again {
            reason: Reason::ConnectionClosed,
        };
        assert_eq!(outcome_of_error(SendError::NotProcessed), again);
        for (error, expected_reason, expected_scope) in [
            (SendError::NoAnswer, Reason::NoAnswer, Scope::Delivery),
            (
                SendError::Unreachable("dns"),
                Reason::ProviderUnreachable,
                Scope::Target,
            ),
        ] {
            let outcome = outcome_of_error(error);
            assert!(
                matches!(outcome, Outcome::Later { reason, scope, .. }
                    if reason == expected_reason && scope == expected_scope),
                "{outcome:?}"
            );
        }
    }

    fn message(content: Content) -> Message {
        Message {
            content,
            ..crate::testing::message([])
        }
    }

    fn providers(app: App) -> Providers {
        let apps = [(app.name.clone(), Arc::new(app))].into();
        Providers::new(
            &apps,
            reqwest::Client::new(),
            testing::test_connector(),
            Metrics::default(),
        )
    }

    #[test]
    fn finds_the_providers_of_an_app() {
        let app = App::for_tests(APP);
        let apps = [app, App::bare("bare")].map(|app| (app.name.clone(), Arc::new(app)));
        let providers = Providers::new(
            &apps.into(),
            reqwest::Client::new(),
            testing::test_connector(),
            Metrics::default(),
        );
        for kind in ProviderKind::ALL {
            let get = |app: &str| providers.get(&app.into(), *kind);
            assert_eq!(get(APP).unwrap().kind(), *kind);
            assert_eq!(get("bare").err(), Some(Reason::ProviderNotConfigured));
            assert_eq!(get("other").err(), Some(Reason::AppNotConfigured));
        }
        assert_eq!(providers.enabled(&APP.into()).len(), 3);
        assert!(providers.enabled(&"other".into()).is_empty());
    }

    #[test]
    fn names_the_provider_for_which_a_message_is_too_large() {
        let check = |providers: &Providers, length| {
            let content = testing::content(json!({ "text": "x".repeat(length) }));
            providers.check_size(&message(content))
        };
        let all = providers(App::for_tests(APP));
        let only_fcm = providers(App {
            apns: None,
            web_push: None,
            ..App::for_tests(APP)
        });
        assert_eq!(check(&all, 3600), Ok(()));
        let too_large = check(&all, 5000).unwrap_err();
        assert_eq!(
            (too_large.provider, too_large.limit),
            (ProviderKind::Apns, 4096)
        );
        assert!(too_large.size > 5000);
        let too_large = check(&only_fcm, 5000).unwrap_err();
        assert_eq!(too_large.provider, ProviderKind::Fcm);
        // The limit of Web Push is lower.
        let frame = check(&all, 5000).unwrap_err().size - 5000;
        let too_large = check(&all, 4096 - frame).unwrap_err();
        assert_eq!(
            (too_large.provider, too_large.limit),
            (ProviderKind::WebPush, 3993)
        );
        assert_eq!(check(&providers(App::bare(APP)), 5000), Ok(()));
    }

    /// It is added for each device, after the size was checked.
    #[test]
    fn the_size_of_a_message_has_its_tracking_token() {
        let plain = App::for_tests(APP);
        let tracked = App {
            tracking: Some(TrackingConfig {
                key: [7; 32].into(),
            }),
            ..App::for_tests(APP)
        };
        let needed = Needed::of(&tracked);
        let token = "t".repeat(TOKEN_LEN);
        let personal = Personal {
            track: Some(&token),
            ..Personal::default()
        };
        let body = Bytes::from_static(b"{}");
        let written = personal.write(&body, 1, false);
        assert_eq!(written.len(), body.len() + needed.token_len);
        assert_eq!(Needed::of(&plain), Needed::default());

        let (plain, tracked) = (providers(plain), providers(tracked));
        let message = message(testing::content(json!({ "text": "x" })));
        let all = plain.enabled(&APP.into()).iter();
        for (plain, tracked) in all.zip(tracked.enabled(&APP.into())) {
            let size_of = |provider: &Arc<dyn Provider>| {
                let variant = Variant::plain(provider.kind().platforms()[0]);
                let about = About::from(&message);
                let prepared = provider.prepare(&message.content, &about, variant);
                prepared.unwrap().size
            };
            assert!(size_of(tracked) >= size_of(plain) + needed.token_len);
        }
    }

    #[test]
    fn code_of_the_app_sees_a_notification_that_can_clear_others() {
        let app = App {
            clear_everywhere: Some(ClearEverywhereConfig {
                silent_updates: false,
            }),
            ..App::for_tests(APP)
        };
        let expected = Needed {
            token_len: 0,
            runs_code: true,
        };
        assert_eq!(Needed::of(&app), expected);
    }

    /// Firebase passes the message on to Apple, whose limit is for the whole payload.
    #[test]
    fn a_message_of_firebase_is_also_checked_for_apple() {
        let providers = providers(App {
            apns: None,
            web_push: None,
            ..App::for_tests(APP)
        });
        let message = message(testing::content(json!({ "text": "\n".repeat(2500) })));
        let variant = Variant::plain(Platform::Ios);
        let provider = &providers.enabled(&APP.into())[0];
        let prepared = provider.prepare(&message.content, &About::from(&message), variant);
        assert_eq!(prepared.err().unwrap().reason, Reason::PayloadTooLarge);
        assert!(providers.check_size(&message).is_err());
    }

    /// The check skips small messages, so this is about the largest of them.
    #[test]
    fn every_provider_takes_a_message_that_is_not_checked() {
        let mut app = App::for_tests(APP);
        // The longest one that the configuration takes.
        let link = "x".repeat(1000);
        app.web_push.as_mut().unwrap().default_link = Some(link.into());
        app.tracking = Some(TrackingConfig {
            key: [7; 32].into(),
        });
        let providers = providers(app);
        for text in ["x", "\u{fc}", "\"", "\u{1}"] {
            let mut message = message(Content::default());
            message.category = Some("a".repeat(32).into());
            while largest_size(&message) <= ALWAYS_FITS {
                let count = message
                    .content
                    .title
                    .map_or(0, |title| title.chars().count());
                message.content.title = Some(text.repeat(count + 1).into());
            }
            let count = message.content.title.unwrap().chars().count();
            let texts = json!({ "title": text.repeat(count - 1) });
            message.content = testing::content(texts);
            for provider in providers.enabled(&APP.into()) {
                for platform in Platform::ALL {
                    let variant = Variant::plain(*platform);
                    let about = About::from(&message);
                    let prepared = provider.prepare(&message.content, &about, variant);
                    assert!(prepared.is_ok(), "{platform:?} {text:?}");
                }
            }
        }
    }
}
