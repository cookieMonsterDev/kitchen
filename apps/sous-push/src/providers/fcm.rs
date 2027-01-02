//! Firebase Cloud Messaging, with its HTTP v1 API.

use std::{borrow::Cow, collections::BTreeMap, num::NonZeroU32, time::Duration};

use bytes::Bytes;
use http::{
    HeaderMap, HeaderValue,
    header::{AUTHORIZATION, CONTENT_TYPE},
    uri::PathAndQuery,
};
use serde::Deserialize;

use crate::{
    config::{App, FcmConfig},
    message::{Activity, ActivityEvent, Address, Content, Device, FcmId},
    model::{Millis, Platform, ProviderKind, Urgency},
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

use super::{
    About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
    Provider, Scope, TargetKey, Variant, address_of, apns, authority, check_limit, documented,
    json::{push_comma, push_field, push_fields, push_name, push_number, push_string},
    push_sous_push, seconds_left, text_with_subtitle_of, words_of,
};

/// Bytes of all names and values in the notification and the data. For an Apple device, bytes of its
/// payload.
const LIMIT: usize = 4096;

/// How the shared part of a body begins. The address of a device goes behind the last brace of the
/// first one, and the time to live behind the second one.
const START: &str = r#"{"message":{"#;
const ANDROID_START: &str = r#"{"message":{"android":{"#;

/// Words of FCM and of the common errors of Google that an answer can have.
const WORDS: &[&str] = &[
    "DEADLINE_EXCEEDED",
    "INTERNAL",
    "INVALID_ARGUMENT",
    "NOT_FOUND",
    "PERMISSION_DENIED",
    "QUOTA_EXCEEDED",
    "RESOURCE_EXHAUSTED",
    "SENDER_ID_MISMATCH",
    "THIRD_PARTY_AUTH_ERROR",
    "THIRD_PARTY_PERMISSION_DENIED",
    "UNAUTHENTICATED",
    "UNAVAILABLE",
    "UNREGISTERED",
    "UNSPECIFIED_ERROR",
];

/// Only these messages tell a limit of one device from the quota of the project. See
/// <https://firebase.google.com/docs/cloud-messaging/throttling-and-quotas>.
const DEVICE_LIMITS: [&str; 2] = [
    "Device quota exceeded",
    "Too many requests to APNs for this device token",
];

/// A longer name of a message is not kept.
const MAX_NAME_LENGTH: usize = 255;

/// The project of an app, whose access all requests to it use.
pub fn target_key(app: &App) -> TargetKey {
    TargetKey {
        app: app.name.clone(),
        provider: ProviderKind::Fcm,
        scope: "".into(),
    }
}

pub struct Fcm {
    path: PathAndQuery,
    messages_per_minute: NonZeroU32,
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
    target: Target,
}

impl Fcm {
    pub fn new(app: &App, config: &FcmConfig) -> Self {
        let path = format!("/v1/projects/{}/messages:send", config.project_id);
        Self {
            path: path.parse().expect("a project ID fits in a path"),
            messages_per_minute: config.messages_per_minute,
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
            target: Target {
                key: target_key(app),
                authority: authority(&config.url),
                alpn: Alpn::H2,
                is_from_device: false,
                is_known_server: false,
                limits: ConnectionLimits {
                    max_connections: config.max_connections.get() as usize,
                    starts_with_one: false,
                },
            },
        }
    }
}

impl Provider for Fcm {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Fcm
    }

    fn prepare(
        &self,
        content: &Content,
        about: &About<'_>,
        variant: Variant,
    ) -> Result<Prepared, Refusal> {
        if let Some(activity) = content
            .extras
            .as_deref()
            .and_then(|extras| extras.activity.as_ref())
        {
            let is_broadcast = activity.event != ActivityEvent::Start && activity.channel.is_some();
            if is_broadcast || !matches!(variant.platform, Platform::Ios | Platform::Macos) {
                return Err(Reason::NotSupported.into());
            }
            let (body, size, insert_at) = for_apple_activity(content, about, activity);
            check_limit(size, LIMIT)?;
            let json = HeaderValue::from_static("application/json");
            return Ok(Prepared {
                id: about.id,
                expires_at: about.expires_at,
                body: body.into(),
                insert_at,
                headers: [(CONTENT_TYPE, json)].into_iter().collect(),
                size,
                limit: LIMIT,
                sealed_plain: None,
            });
        }

        let is_silent = content.is_silent();
        let language = variant.language.as_deref();
        let grouped_body = variant
            .grouped
            .map(|count| self.grouped_text.render(language, count));
        let (body, size, insert_at, sealed_plain) = if variant.is_sealed && !is_silent {
            let (plain, field_len) =
                crate::sealing::prepare_sealed(content, language, grouped_body.as_deref(), false)?;
            let neutral = self.neutral_text.text(language);
            let (body, base_size, insert_at) = match variant.platform {
                Platform::Ios | Platform::Macos => for_apple_sealed(about, neutral),
                _ => for_android_sealed(about, neutral),
            };
            (body, base_size + field_len, insert_at, plain)
        } else {
            let (body, size, insert_at) = match variant.platform {
                Platform::Ios | Platform::Macos => for_apple(
                    content,
                    about,
                    language,
                    grouped_body.as_deref(),
                    self.needed.runs_code,
                ),
                _ => for_android(content, about, language, grouped_body.as_deref()),
            };
            (body, size, insert_at, None)
        };
        let size = size + self.needed.token_len;
        check_limit(size, LIMIT)?;
        let json = HeaderValue::from_static("application/json");
        Ok(Prepared {
            id: about.id,
            expires_at: about.expires_at,
            body: body.into(),
            insert_at,
            headers: [(CONTENT_TYPE, json)].into_iter().collect(),
            size,
            limit: LIMIT,
            sealed_plain,
        })
    }

    fn shared(&self, prepared: &Prepared, now: Millis) -> (HeaderMap, Bytes) {
        let mut body = Vec::with_capacity(prepared.body.len() + 40);
        body.extend_from_slice(START.as_bytes());
        push_shared(&mut body, prepared, &Personal::default(), now);
        (prepared.headers.clone(), body.into())
    }

    fn request(
        &self,
        prepared: &Prepared,
        personal: &Personal<'_>,
        device: &Device,
        access: &Access,
        now: Millis,
    ) -> Result<PushRequest, Refusal> {
        let Address::Fcm { id, kind } = address_of(device)? else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        let sealed = crate::sealing::seal_for_device(prepared, personal, device)?;
        let personal = Personal {
            sealed: sealed.as_deref(),
            ..*personal
        };
        let mut body = Vec::with_capacity(
            prepared.body.len() + id.len() + sealed.as_deref().map_or(0, str::len) + 56,
        );
        body.extend_from_slice(START.as_bytes());
        let name = match kind {
            FcmId::Token => "token",
            FcmId::Fid => "fid",
        };
        push_field(&mut body, name, id);
        push_shared(&mut body, prepared, &personal, now);
        let mut headers = prepared.headers.clone();
        headers.insert(AUTHORIZATION, access.authorization.clone());
        Ok(PushRequest {
            path: self.path.clone(),
            headers,
            body: body.into(),
        })
    }

    fn outcome(&self, answer: &Answer, _: &Device, _: Option<Millis>, now: Millis) -> Outcome {
        if answer.status.is_success() {
            return Outcome::Accepted {
                provider_id: message_name(&answer.body),
            };
        }
        let error = read_error(&answer.body);
        let fcm_code = error.fcm_code();
        let word = documented(WORDS, fcm_code.unwrap_or(&error.status));
        let words = words_of(word, answer);
        let later = |first, reason, scope, words| {
            let wait = Backoff::doubling(Duration::from_secs(first)).as_asked(answer, now);
            Outcome::later(wait, reason, scope, words)
        };
        match (answer.status.as_u16(), fcm_code) {
            (404, Some("UNREGISTERED")) => Outcome::gone(words),
            (403, Some("SENDER_ID_MISMATCH")) => Outcome::invalid(Reason::AddressOfOtherApp, words),
            (400, _) if error.names_other_field() => Outcome::failed(Reason::RequestRefused, words),
            // It can be the content as well, so the device is never removed for it.
            (400, Some("INVALID_ARGUMENT")) => Outcome::invalid(Reason::AddressInvalid, words),
            (400, None) if error.names_address() => Outcome::invalid(Reason::AddressInvalid, words),
            (400, _) => Outcome::failed(Reason::RequestRefused, words),
            // The key for Apple in the Firebase project. Android devices can still be reached.
            (401, Some("THIRD_PARTY_AUTH_ERROR"))
            | (403, Some("THIRD_PARTY_PERMISSION_DENIED")) => {
                Outcome::invalid(Reason::CredentialsRefused, words)
            }
            (401, None) => Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer: words,
                needs_new_token: true,
            },
            // A wrong project, an API that is off, or a missing role.
            (403 | 404, None) => Outcome::refused(Reason::CredentialsRefused, words),
            (429, _) if error.is_limit_of_device() => {
                later(60, Reason::DeviceThrottled, Scope::Device, words)
            }
            (429, _) => later(60, Reason::ProviderThrottled, Scope::Target, words),
            (500.., _) => Outcome::unavailable(answer, words, now),
            _ => Outcome::failed(Reason::UnexpectedAnswer, words),
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        match address_of(device)? {
            Address::Fcm { .. } => Ok(self.target.key.clone()),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, _: &TargetKey) -> Target {
        self.target.clone()
    }

    fn limit(&self) -> Option<(NonZeroU32, Duration)> {
        Some((self.messages_per_minute, Duration::from_mins(1)))
    }
}

/// Appends the shared part, with the seconds that are left. For Apple devices, it has the time when the
/// message expires.
fn push_shared(body: &mut Vec<u8>, prepared: &Prepared, personal: &Personal<'_>, now: Millis) {
    let is_android = prepared.body.starts_with(ANDROID_START.as_bytes());
    let personalized = if let Some(activity_token) = personal.activity_token {
        let mut extra = Vec::with_capacity(activity_token.len() + 32);
        extra.extend_from_slice(br#","live_activity_token":"#);
        push_string(&mut extra, activity_token);
        let mut out = Vec::with_capacity(prepared.body.len() + extra.len());
        out.extend_from_slice(&prepared.body[..prepared.insert_at]);
        out.extend_from_slice(&extra);
        out.extend_from_slice(&prepared.body[prepared.insert_at..]);
        Bytes::from(out)
    } else {
        personal.write(&prepared.body, prepared.insert_at, is_android)
    };
    let shared = match personalized.strip_prefix(ANDROID_START.as_bytes()) {
        Some(shared) => {
            let seconds = seconds_left(prepared.expires_at, now);
            push_name(body, "android");
            body.push(b'{');
            push_field(body, "ttl", &format!("{seconds}s"));
            shared
        }
        None => &personalized[START.len()..],
    };
    push_comma(body);
    body.extend_from_slice(shared);
}

/// Data-only FCM Android body for a sealed notification so `FirebaseMessagingService` always runs
/// in the background, decrypts `sous_push.sealed`, and falls back to `sous_push.neutral` on failure.
fn for_android_sealed(about: &About<'_>, neutral_text: &str) -> (Vec<u8>, usize, usize) {
    let mut size = 0;
    let mut push = |body: &mut Vec<u8>, name: &str, text: &str| {
        push_field(body, name, text);
        size += name.len() + text.len();
    };
    let mut body = Vec::with_capacity(neutral_text.len() + 240);
    body.extend_from_slice(ANDROID_START.as_bytes());
    let priority = match about.urgency {
        Urgency::Low => "NORMAL",
        Urgency::Normal | Urgency::Urgent => "HIGH",
    };
    push_field(&mut body, "priority", priority);
    body.push(b'}');

    push_name(&mut body, "data");
    body.push(b'{');
    let mut reference = Vec::with_capacity(neutral_text.len() + 140);
    reference.push(b'{');
    push_field(&mut reference, "id", &about.id.to_string());
    push_field(&mut reference, "replace_id", &about.replace_id.text());
    if let Some(category) = about.category {
        push_field(&mut reference, "category", category);
    }
    push_field(&mut reference, "neutral", neutral_text);
    reference.push(b'}');
    let reference = str::from_utf8(&reference).expect("JSON is text");
    push(&mut body, "sous_push", reference);
    // Right before `}"` at the end of the escaped JSON string value of `sous_push`.
    let insert_at = body.len() - 2;
    body.extend_from_slice(b"}}}");
    (body, size, insert_at)
}

/// Sealed Apple body routed through FCM (`mutable-content: 1`, neutral alert text, `sous_push`).
fn for_apple_sealed(about: &About<'_>, neutral_text: &str) -> (Vec<u8>, usize, usize) {
    let (payload, payload_insert_at) = apns::sealed_payload_with_insert(about, neutral_text);
    let mut body = Vec::with_capacity(payload.len() + 200);
    body.extend_from_slice(START.as_bytes());
    push_name(&mut body, "apns");
    body.push(b'{');
    push_name(&mut body, "headers");
    body.push(b'{');
    push_field(&mut body, "apns-priority", apns::priority(about.urgency));
    push_field(
        &mut body,
        "apns-expiration",
        &apns::expiration(about).to_string(),
    );
    push_field(&mut body, "apns-collapse-id", &about.replace_id.text());
    body.push(b'}');
    push_name(&mut body, "payload");
    let insert_at = body.len() + payload_insert_at;
    body.extend_from_slice(&payload);
    body.extend_from_slice(b"}}}");
    (body, payload.len(), insert_at)
}

/// The shared part of a body, its size as FCM counts it, and the insert offset for personal fields.
fn for_android(
    content: &Content,
    about: &About<'_>,
    language: Option<&str>,
    grouped_body: Option<&str>,
) -> (Vec<u8>, usize, usize) {
    let extras = content.extras.as_deref();
    let is_silent = extras.is_some_and(|extras| extras.is_silent);
    let mut size = 0;
    let mut push = |body: &mut Vec<u8>, name: &str, text: &str| {
        push_field(body, name, text);
        size += name.len() + text.len();
    };
    let mut body = Vec::with_capacity(content.size() + 320);
    body.extend_from_slice(ANDROID_START.as_bytes());
    if is_silent {
        // FCM lowers priority for apps that send HIGH priority messages without showing a
        // notification; silent updates always use NORMAL.
        push_field(&mut body, "priority", "NORMAL");
        body.push(b'}');

        push_name(&mut body, "data");
        body.push(b'{');
        let mut reference = Vec::new();
        push_sous_push(
            &mut reference,
            about.id,
            content.link.as_deref(),
            extras,
            false,
            false,
            true,
        );
        let reference = str::from_utf8(&reference).expect("JSON is text");
        push(&mut body, "sous_push", reference);
        let insert_at = body.len() - 2;
        if let Some(data) = &content.data {
            push_fields(&mut body, data);
            size += size_of_data(data.get());
        }
        body.extend_from_slice(b"}}}");
        return (body, size, insert_at);
    }

    let resolved = crate::templates::resolve_texts(content, language);
    let priority = match about.urgency {
        Urgency::Low => "NORMAL",
        Urgency::Normal | Urgency::Urgent => "HIGH",
    };
    push_field(&mut body, "priority", priority);
    push_name(&mut body, "notification");
    body.push(b'{');
    push(&mut body, "tag", &about.replace_id.text());
    if let Some(category) = about.category {
        push(&mut body, "channel_id", category);
    }
    if let Some(sound) = extras.and_then(|extras| extras.sound.as_deref()) {
        push(&mut body, "sound", sound);
    }
    let mut badge_size = 0;
    if let Some(badge) = extras.and_then(|extras| extras.badge) {
        push_number(&mut body, "notification_count", badge);
        badge_size = "notification_count".len() + badge.to_string().len();
    }
    body.extend_from_slice(b"}}");

    push_name(&mut body, "notification");
    body.push(b'{');
    if let Some(grouped) = grouped_body {
        push(&mut body, "body", grouped);
    } else {
        if let Some(title) = resolved.title {
            push(&mut body, "title", title);
        }
        if let Some(text) = text_with_subtitle_of(resolved.subtitle, resolved.text) {
            push(&mut body, "body", &text);
        }
        if let Some(image) = extras.and_then(|extras| extras.image.as_deref()) {
            push(&mut body, "image", image);
        }
    }
    body.push(b'}');

    push_name(&mut body, "data");
    body.push(b'{');
    let mut reference = Vec::new();
    push_sous_push(
        &mut reference,
        about.id,
        content.link.as_deref(),
        extras,
        false,
        true,
        false,
    );
    let reference = str::from_utf8(&reference).expect("JSON is text");
    push(&mut body, "sous_push", reference);
    size += badge_size;
    // Right before `}"` at the end of the escaped JSON string value of `sous_push`.
    let insert_at = body.len() - 2;
    if let Some(data) = &content.data {
        push_fields(&mut body, data);
        size += size_of_data(data.get());
    }
    body.extend_from_slice(b"}}}");
    (body, size, insert_at)
}

/// The names and values of an object without the escapes of JSON.
fn size_of_data(data: &str) -> usize {
    #[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
    #[serde(transparent)]
    struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

    match serde_json::from_str::<BTreeMap<Text<'_>, Text<'_>>>(data) {
        Ok(fields) => fields
            .iter()
            .map(|(name, text)| name.0.len() + text.0.len())
            .sum(),
        Err(_) => data.len(),
    }
}

/// The shared part of a Live Activity body for an iOS/macOS device routed through FCM.
/// `insert_at` points right before the closing `}` of `apns` so [`push_shared`] can splice
/// `,"live_activity_token":"..."` per device.
fn for_apple_activity(
    content: &Content,
    about: &About<'_>,
    activity: &Activity,
) -> (Vec<u8>, usize, usize) {
    let payload = apns::activity_payload(content, about, activity);
    let mut body = Vec::with_capacity(payload.len() + 200);
    body.extend_from_slice(START.as_bytes());
    push_name(&mut body, "apns");
    body.push(b'{');
    push_name(&mut body, "headers");
    body.push(b'{');
    push_field(&mut body, "apns-push-type", "liveactivity");
    push_field(&mut body, "apns-priority", apns::priority(about.urgency));
    push_field(
        &mut body,
        "apns-expiration",
        &apns::expiration(about).to_string(),
    );
    body.push(b'}');
    push_name(&mut body, "payload");
    body.extend_from_slice(&payload);
    let insert_at = body.len();
    body.extend_from_slice(b"}}}");
    (body, payload.len(), insert_at)
}

/// The shared part of a body, the size of the payload in it, and the insert offset for personal fields.
fn for_apple(
    content: &Content,
    about: &About<'_>,
    language: Option<&str>,
    grouped_body: Option<&str>,
    runs_code: bool,
) -> (Vec<u8>, usize, usize) {
    let extras = content.extras.as_deref();
    let is_silent = extras.is_some_and(|extras| extras.is_silent);
    let (payload, payload_insert_at) =
        apns::payload_with_insert(content, about, language, grouped_body, runs_code);
    let mut body = Vec::with_capacity(payload.len() + 200);
    body.extend_from_slice(START.as_bytes());
    push_name(&mut body, "apns");
    body.push(b'{');
    push_name(&mut body, "headers");
    body.push(b'{');
    if is_silent {
        push_field(&mut body, "apns-push-type", "background");
        push_field(&mut body, "apns-priority", "5");
    } else {
        push_field(&mut body, "apns-priority", apns::priority(about.urgency));
    }
    push_field(
        &mut body,
        "apns-expiration",
        &apns::expiration(about).to_string(),
    );
    push_field(&mut body, "apns-collapse-id", &about.replace_id.text());
    body.push(b'}');
    push_name(&mut body, "payload");
    let insert_at = body.len() + payload_insert_at;
    body.extend_from_slice(&payload);
    if !is_silent && let Some(image) = extras.and_then(|extras| extras.image.as_deref()) {
        push_name(&mut body, "fcm_options");
        body.push(b'{');
        push_field(&mut body, "image", image);
        body.push(b'}');
    }
    body.extend_from_slice(b"}}}");
    (body, payload.len(), insert_at)
}

/// The last part of `projects/shop/messages/0:1500415314455276%31bd1c9631bd1c96`.
fn message_name(body: &[u8]) -> Option<Box<str>> {
    #[derive(Deserialize)]
    struct Accepted<'a> {
        #[serde(borrow)]
        name: Cow<'a, str>,
    }

    let accepted: Accepted<'_> = serde_json::from_slice(body).ok()?;
    let name = accepted.name.rsplit('/').next()?;
    let is_name = name.len() <= MAX_NAME_LENGTH && name.bytes().all(|byte| byte.is_ascii_graphic());
    (is_name && !name.is_empty()).then(|| name.into())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct GoogleError {
    status: Box<str>,
    message: Box<str>,
    details: Vec<Detail>,
}

/// FCM writes its names in both ways.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Detail {
    #[serde(rename = "@type")]
    kind: Box<str>,
    #[serde(rename = "errorCode", alias = "error_code")]
    error_code: Option<Box<str>>,
    #[serde(rename = "fieldViolations", alias = "field_violations")]
    field_violations: Vec<FieldViolation>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FieldViolation {
    field: Box<str>,
}

fn read_error(body: &[u8]) -> GoogleError {
    #[derive(Deserialize)]
    struct Body {
        error: GoogleError,
    }

    let body = serde_json::from_slice(body);
    body.map(|Body { error }| error).unwrap_or_default()
}

impl GoogleError {
    /// The code of FCM itself. Without it, the error is about the request to Google and not about the
    /// message.
    fn fcm_code(&self) -> Option<&str> {
        let mut details = self.details.iter();
        details.find_map(|detail| {
            let is_fcm = detail.kind.ends_with("FcmError");
            detail.error_code.as_deref().filter(|_| is_fcm)
        })
    }

    fn fields(&self) -> impl Iterator<Item = &str> {
        let violations = self
            .details
            .iter()
            .flat_map(|detail| &detail.field_violations);
        violations.map(|violation| &*violation.field)
    }

    fn names_address(&self) -> bool {
        self.fields().any(is_address)
    }

    fn names_other_field(&self) -> bool {
        self.fields().any(|field| !is_address(field))
    }

    fn is_limit_of_device(&self) -> bool {
        DEVICE_LIMITS
            .iter()
            .any(|limit| self.message.contains(limit))
    }
}

fn is_address(field: &str) -> bool {
    matches!(field, "message.token" | "message.fid")
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use serde_json::{Value, json};

    use super::*;
    use crate::{
        providers::testing::{
            CREATED_AT, about, access, answer, assert_hides, assert_previewed, content, head_of,
        },
        story::Words,
        testing::{self, APP},
    };

    fn provider() -> &'static Fcm {
        static PROVIDER: LazyLock<Fcm> = LazyLock::new(|| {
            let app = App::for_tests(APP);
            Fcm::new(&app, app.fcm.as_ref().unwrap())
        });
        &PROVIDER
    }

    fn phone() -> Device {
        testing::device(
            "ann",
            "phone",
            testing::fcm("bk3RNwTe3H0:CI2k_HHwgIpoDKCIZvvDMExUdFQ3P1"),
        )
    }

    fn order() -> Content {
        content(json!({
            "title": "Your \"order\"",
            "subtitle": "Number 1042",
            "text": "It is on its way.",
            "data": { "order": "1042", "name": "\u{fc}" },
            "link": "https://shop.example/orders/1042",
        }))
    }

    fn request(content: &Content, about: &About<'_>, device: &Device, now: Millis) -> PushRequest {
        let variant = Variant::plain(device.platform);
        let prepared = provider().prepare(content, about, variant).unwrap();
        let request = provider()
            .request(&prepared, &Personal::default(), device, &access(), now)
            .unwrap();
        assert_previewed(provider(), &prepared, now, &request, &request.body);
        request
    }

    /// The fields are of <https://firebase.google.com/docs/reference/fcm/rest/v1/projects.messages>.
    #[test]
    fn makes_a_request_for_android() {
        let request = request(&order(), &about(), &phone(), CREATED_AT + 1500);
        assert_eq!(
            head_of(&request),
            [
                "POST /v1/projects/shop-example/messages:send",
                "authorization: Bearer fake",
                "content-type: application/json",
            ]
        );
        let expected = concat!(
            r#"{"message":{"token":"bk3RNwTe3H0:CI2k_HHwgIpoDKCIZvvDMExUdFQ3P1","#,
            r#""android":{"ttl":"3598s","priority":"HIGH","#,
            r#""notification":{"tag":"CWMFe_vx6q76TlnHhaequQ","channel_id":"orders"}},"#,
            r#""notification":{"title":"Your \"order\"","body":"Number 1042\nIt is on its way."},"#,
            r#""data":{"sous_push":"{\"id\":\"msg_01a2ce8bd40070008000000000000001\","#,
            r#"\"link\":\"https://shop.example/orders/1042\"}","name":"ü","order":"1042"}}}"#,
        );
        assert_eq!(str::from_utf8(&request.body).unwrap(), expected);
    }

    /// <https://firebase.google.com/docs/reference/fcm/rest/v1/projects.messages#apnsconfig>
    #[test]
    fn makes_a_request_for_an_apple_device() {
        let mut device = phone();
        device.platform = Platform::Ios;
        device.address = Some(Address::Fcm {
            id: "cR1fYyNtTkmFvEXAMPLE".into(),
            kind: FcmId::Fid,
        });
        let request = request(&order(), &about(), &device, CREATED_AT);
        let body = str::from_utf8(&request.body).unwrap();
        let start = concat!(
            r#"{"message":{"fid":"cR1fYyNtTkmFvEXAMPLE","apns":{"headers":{"apns-priority":"10","#,
            r#""apns-expiration":"1798765200","apns-collapse-id":"CWMFe_vx6q76TlnHhaequQ"},"#,
            r#""payload":"#,
        );
        let payload = apns::payload(&order(), &about());
        let payload = str::from_utf8(&payload).unwrap();
        assert_eq!(body, format!("{start}{payload}}}}}}}"));
    }

    #[test]
    fn leaves_out_what_a_message_does_not_have() {
        let about = About {
            urgency: Urgency::Low,
            category: None,
            expires_at: CREATED_AT,
            ..about()
        };
        let content = content(json!({ "subtitle": "Hello" }));
        let request = request(&content, &about, &phone(), CREATED_AT + 5);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let expected = json!({ "message": {
            "token": "bk3RNwTe3H0:CI2k_HHwgIpoDKCIZvvDMExUdFQ3P1",
            "android": {
                "ttl": "0s",
                "priority": "NORMAL",
                "notification": { "tag": "CWMFe_vx6q76TlnHhaequQ" },
            },
            "notification": { "body": "Hello" },
            "data": { "sous_push": r#"{"id":"msg_01a2ce8bd40070008000000000000001"}"# },
        } });
        assert_eq!(body, expected);
    }

    #[test]
    fn asks_for_at_most_28_days() {
        let about = About {
            expires_at: Millis::MAX,
            ..about()
        };
        let request = request(&order(), &about, &phone(), CREATED_AT);
        let body = str::from_utf8(&request.body).unwrap();
        assert!(body.contains(r#""ttl":"2419200s""#), "{body}");
    }

    /// The limit is of <https://firebase.google.com/docs/cloud-messaging/error-codes>: "4096 bytes for
    /// most messages. This includes both the keys and the values."
    #[test]
    fn a_message_has_at_most_4096_bytes() {
        for platform in [Platform::Android, Platform::Ios] {
            let prepare = |length| {
                let content = content(json!({ "text": "x".repeat(length) }));
                provider().prepare(&content, &about(), Variant::plain(platform))
            };
            let largest = 4096 - prepare(0).unwrap().size;
            assert_eq!(prepare(largest).unwrap().size, 4096);
            let refusal = prepare(largest + 1).err().unwrap();
            assert_eq!(refusal.reason, Reason::PayloadTooLarge);
            assert_eq!(refusal.size, Some((4097, 4096)));
        }
    }

    #[test]
    fn counts_names_and_values_without_escapes() {
        let content = content(json!({
            "title": "\"",
            "text": "\u{fc}",
            "data": { "a\"": "\n", "b": "" },
        }));
        let variant = Variant::plain(Platform::Android);
        let prepared = provider().prepare(&content, &about(), variant).unwrap();
        let expected = [
            ("tag", "CWMFe_vx6q76TlnHhaequQ"),
            ("channel_id", "orders"),
            ("title", "\""),
            ("body", "\u{fc}"),
            (
                "sous_push",
                r#"{"id":"msg_01a2ce8bd40070008000000000000001"}"#,
            ),
            ("a\"", "\n"),
            ("b", ""),
        ];
        let expected = expected.map(|(name, value)| name.len() + value.len());
        assert_eq!(prepared.size, expected.iter().sum::<usize>());
    }

    #[test]
    fn the_whole_project_is_one_target() {
        let key = provider().target(&phone()).unwrap();
        let target = provider().connection_to(&key);
        assert_eq!((&*key.scope, target.key == key), ("", true));
        assert_eq!(target.authority, "fcm.googleapis.com");
        assert_eq!(target.alpn, Alpn::H2);
        assert!(!target.limits.starts_with_one && !target.is_from_device);
        let other = testing::device("ann", "phone", testing::apns("aa"));
        let refusal = provider().target(&other).unwrap_err();
        assert_eq!(refusal, Reason::ProviderNotConfigured.into());
    }

    fn outcome(answer: &Answer) -> Outcome {
        provider().outcome(answer, &phone(), None, CREATED_AT)
    }

    /// An answer with a code of FCM, as in
    /// <https://firebase.google.com/docs/cloud-messaging/error-codes>.
    fn fcm_error(status: u16, code: &str, message: &str) -> Answer {
        error(
            status,
            message,
            json!([{
                "@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError",
                "errorCode": code,
            }]),
        )
    }

    fn error(status: u16, message: &str, details: Value) -> Answer {
        let error = json!({ "code": status, "message": message, "details": details });
        answer(status, &[], json!({ "error": error }).to_string())
    }

    fn wrong_field(field: &str) -> Value {
        json!([{
            "@type": "type.googleapis.com/google.rpc.BadRequest",
            "fieldViolations": [{ "field": field, "description": "wrong" }],
        }])
    }

    #[test]
    fn keeps_the_name_of_an_accepted_message() {
        let accepted = |body: &str| match outcome(&answer(200, &[], body)) {
            Outcome::Accepted { provider_id } => provider_id,
            other => panic!("{other:?}"),
        };
        // Of <https://firebase.google.com/docs/cloud-messaging/send/v1-api>.
        let name =
            accepted(r#"{"name":"projects/myproject-b5ae1/messages/0:1500415314455276%31bd1c96"}"#);
        assert_eq!(name.as_deref(), Some("0:1500415314455276%31bd1c96"));
        let long = json!({ "name": "x".repeat(256) }).to_string();
        for body in ["", "{}", r#"{"name":""}"#, r#"{"name":"a b"}"#, &long] {
            assert_eq!(accepted(body), None, "{body}");
        }
    }

    #[test]
    fn knows_what_a_code_means() {
        let device_quota = "Device quota exceeded.";
        let apple_limit = "Too many requests to APNs for this device token.";
        let later = |seconds, reason, scope| {
            let wait = Backoff::doubling(Duration::from_secs(seconds));
            move |word| Outcome::later(wait, reason, scope, word)
        };
        let device_throttled = later(60, Reason::DeviceThrottled, Scope::Device);
        let throttled = later(60, Reason::ProviderThrottled, Scope::Target);
        let unavailable = later(10, Reason::ProviderUnavailable, Scope::Delivery);
        let invalid = |reason| move |word| Outcome::invalid(reason, word);
        type Row<'a> = (u16, &'static str, &'a str, &'a dyn Fn(Words) -> Outcome);
        let rows: &[Row] = &[
            (404, "UNREGISTERED", "", &Outcome::gone),
            (
                400,
                "INVALID_ARGUMENT",
                "",
                &invalid(Reason::AddressInvalid),
            ),
            (
                403,
                "SENDER_ID_MISMATCH",
                "",
                &invalid(Reason::AddressOfOtherApp),
            ),
            (
                401,
                "THIRD_PARTY_AUTH_ERROR",
                "",
                &invalid(Reason::CredentialsRefused),
            ),
            (
                403,
                "THIRD_PARTY_PERMISSION_DENIED",
                "",
                &invalid(Reason::CredentialsRefused),
            ),
            (429, "QUOTA_EXCEEDED", device_quota, &device_throttled),
            (429, "QUOTA_EXCEEDED", apple_limit, &device_throttled),
            (429, "QUOTA_EXCEEDED", "Quota exceeded.", &throttled),
            (503, "UNAVAILABLE", "", &unavailable),
            (500, "INTERNAL", "", &unavailable),
        ];
        for (status, code, message, expected) in rows {
            let expected = expected((*code).into());
            let mut answer = fcm_error(*status, code, message);
            assert_eq!(outcome(&answer), expected, "{status} {code}");
            let body = str::from_utf8(&answer.body).unwrap();
            answer.body = body.replace("errorCode", "error_code").into();
            assert_eq!(
                outcome(&answer),
                expected,
                "{status} {code} in the other spelling"
            );
        }
    }

    #[test]
    fn tells_a_wrong_address_from_a_wrong_message() {
        let failed = Outcome::failed(Reason::RequestRefused, "status 400".into());
        for field in ["message.data[0].value", "message.android.ttl", "message"] {
            assert_eq!(
                outcome(&error(400, "", wrong_field(field))),
                failed,
                "{field}"
            );
        }
        for details in [json!([]), json!(null)] {
            assert_eq!(outcome(&error(400, "", details)), failed);
        }
        let invalid = Outcome::invalid(Reason::AddressInvalid, "status 400".into());
        for field in ["message.token", "message.fid"] {
            let mut answer = error(400, "", wrong_field(field));
            assert_eq!(outcome(&answer), invalid, "{field}");
            let body = str::from_utf8(&answer.body).unwrap();
            answer.body = body.replace("fieldViolations", "field_violations").into();
            assert_eq!(outcome(&answer), invalid, "{field} in the other spelling");
        }
    }

    /// Without a code of FCM, Google refused the request and not the device.
    #[test]
    fn never_removes_a_device_without_a_code_of_fcm() {
        let refused = |needs_new_token| {
            move |answer| Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer,
                needs_new_token,
            }
        };
        for (status, word, expected) in [
            (401, "UNAUTHENTICATED", refused(true)),
            (403, "PERMISSION_DENIED", refused(false)),
            (404, "NOT_FOUND", refused(false)),
        ] {
            let body = json!({ "error": { "code": status, "status": word } }).to_string();
            assert_eq!(outcome(&answer(status, &[], body)), expected(word.into()));
            let words = format!("status {status}").into();
            assert_eq!(outcome(&answer(status, &[], "<html>")), expected(words));
        }
        // The common error of Google has a code as well, but in another detail.
        let details =
            json!([{ "@type": "type.googleapis.com/other", "errorCode": "UNREGISTERED" }]);
        assert_eq!(
            outcome(&error(404, "", details)),
            refused(false)("status 404".into())
        );
    }

    #[test]
    fn decides_by_the_status_without_a_known_code() {
        for (status, code, reason) in [
            (400, "NEW", Reason::RequestRefused),
            (302, "NEW", Reason::UnexpectedAnswer),
            (401, "NEW", Reason::UnexpectedAnswer),
            (403, "NEW", Reason::UnexpectedAnswer),
            (404, "NEW", Reason::UnexpectedAnswer),
            (410, "UNREGISTERED", Reason::UnexpectedAnswer),
        ] {
            let outcome = outcome(&fcm_error(status, code, ""));
            assert!(
                matches!(outcome, Outcome::Failed { reason: actual, counts_as_invalid: false, .. }
                    if actual == reason),
                "{outcome:?}"
            );
        }
        for (status, reason, scope) in [
            (429, Reason::ProviderThrottled, Scope::Target),
            (502, Reason::ProviderUnavailable, Scope::Delivery),
        ] {
            let outcome = outcome(&answer(status, &[], "<html>"));
            assert!(
                matches!(outcome, Outcome::Later { reason: actual, scope: waits, .. }
                    if (actual, waits) == (reason, scope)),
                "{outcome:?}"
            );
        }
    }

    /// Google documents no form for it. Its other services send seconds, and a proxy can send a date.
    #[test]
    fn everything_waits_as_long_as_google_asks() {
        for asked in ["120", "Fri, 01 Jan 2027 00:02:00 GMT"] {
            for status in [429, 503] {
                let outcome = outcome(&answer(status, &[("retry-after", asked)], ""));
                assert!(
                    matches!(outcome, Outcome::Later { wait, scope: Scope::Target, .. }
                        if wait.at_least == Some(Duration::from_secs(120))),
                    "{outcome:?}"
                );
            }
        }
    }

    #[test]
    fn maps_rich_fields_for_android_and_apple() {
        use crate::message::{Action, Extras};

        let mut content = content(json!({
            "title": "Order ready",
            "text": "Pick it up.",
            "link": "https://shop.example/orders/7",
            "data": { "order": "7" },
        }));
        content.extras = Some(Box::new(Extras {
            image: Some("https://cdn.shop.example/order.png".into()),
            actions: vec![Action {
                id: "reply".into(),
                title: "Reply".into(),
                link: Some("https://shop.example/reply".into()),
            }],
            sound: Some("ding".into()),
            badge: Some(5),
            ..Extras::default()
        }));

        let android_req = request(&content, &about(), &phone(), CREATED_AT);
        let android_body: Value = serde_json::from_slice(&android_req.body).unwrap();
        assert_eq!(
            android_body["message"]["notification"],
            json!({
                "title": "Order ready",
                "body": "Pick it up.",
                "image": "https://cdn.shop.example/order.png"
            })
        );
        assert_eq!(
            android_body["message"]["android"]["notification"],
            json!({
                "tag": "CWMFe_vx6q76TlnHhaequQ",
                "channel_id": "orders",
                "sound": "ding",
                "notification_count": 5
            })
        );
        let sous_push: Value = serde_json::from_str(
            android_body["message"]["data"]["sous_push"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            sous_push,
            json!({
                "id": "msg_01a2ce8bd40070008000000000000001",
                "link": "https://shop.example/orders/7",
                "actions": [{ "id": "reply", "title": "Reply", "link": "https://shop.example/reply" }]
            })
        );

        let mut ios = phone();
        ios.platform = Platform::Ios;
        let ios_req = request(&content, &about(), &ios, CREATED_AT);
        let ios_body: Value = serde_json::from_slice(&ios_req.body).unwrap();
        assert_eq!(
            ios_body["message"]["apns"]["fcm_options"],
            json!({ "image": "https://cdn.shop.example/order.png" })
        );
        assert_eq!(
            ios_body["message"]["apns"]["payload"]["aps"]["mutable-content"],
            1
        );
        assert_eq!(ios_body["message"]["apns"]["payload"]["aps"]["badge"], 5);
    }

    #[test]
    fn maps_silent_data_only_for_android_and_background_for_apple() {
        use crate::{message::Extras, model::ReplaceId};

        let clear_id = ReplaceId::of(&APP.into(), "chat-9");
        let mut content = content(json!({ "data": { "sync": "true" } }));
        content.extras = Some(Box::new(Extras {
            is_silent: true,
            clear: vec![clear_id],
            ..Extras::default()
        }));

        // Android: data-only, NORMAL priority, no notification blocks.
        let android_req = request(&content, &about(), &phone(), CREATED_AT);
        let android_body: Value = serde_json::from_slice(&android_req.body).unwrap();
        assert!(android_body["message"].get("notification").is_none());
        assert!(
            android_body["message"]["android"]
                .get("notification")
                .is_none()
        );
        assert_eq!(android_body["message"]["android"]["priority"], "NORMAL");
        let sous_push: Value = serde_json::from_str(
            android_body["message"]["data"]["sous_push"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            sous_push,
            json!({
                "id": "msg_01a2ce8bd40070008000000000000001",
                "silent": true,
                "clear": [clear_id.text()]
            })
        );
        assert_eq!(android_body["message"]["data"]["sync"], "true");

        // Apple via FCM: apns-push-type background, apns-priority 5, content-available: 1.
        let mut ios = phone();
        ios.platform = Platform::Ios;
        let ios_req = request(&content, &about(), &ios, CREATED_AT);
        let ios_body: Value = serde_json::from_slice(&ios_req.body).unwrap();
        assert_eq!(
            ios_body["message"]["apns"]["headers"]["apns-push-type"],
            "background"
        );
        assert_eq!(ios_body["message"]["apns"]["headers"]["apns-priority"], "5");
        assert_eq!(
            ios_body["message"]["apns"]["payload"]["aps"],
            json!({ "content-available": 1 })
        );
    }

    #[test]
    fn an_outcome_has_no_free_text() {
        let mut bodies = vec!["hunter2".to_owned()];
        for status in ["hunter2", "INTERNAL"] {
            for code in ["hunter2", "UNREGISTERED", "QUOTA_EXCEEDED"] {
                let details = json!([
                    { "@type": "google.firebase.fcm.v1.FcmError", "errorCode": code },
                    { "@type": "google.rpc.BadRequest", "fieldViolations": [{ "field": "hunter2" }] },
                ]);
                let error = json!({ "status": status, "message": "hunter2", "details": details });
                bodies.push(json!({ "error": error }).to_string());
            }
        }
        assert_hides(provider(), &phone(), "hunter2", &bodies);
    }

    #[test]
    fn builds_live_activity_request_with_live_activity_token_for_ios() {
        use crate::message::{Activity, ActivityEvent, Extras};
        use serde_json::value::RawValue;

        let content = Content {
            extras: Some(Box::new(Extras {
                activity: Some(Activity {
                    event: ActivityEvent::Update,
                    kind: "DeliveryAttributes".into(),
                    name: "order-7".into(),
                    channel: None,
                    stores: None,
                    attributes: None,
                    state: RawValue::from_string(r#"{"status":"arriving"}"#.into()).unwrap(),
                    stale_at: None,
                    dismiss_at: None,
                }),
                ..Extras::default()
            })),
            ..Content::default()
        };

        // Android is not supported for Apple Live Activities.
        assert_eq!(
            provider()
                .prepare(&content, &about(), Variant::plain(Platform::Android))
                .err()
                .map(|r| r.reason),
            Some(Reason::NotSupported)
        );

        let mut ios = phone();
        ios.platform = Platform::Ios;
        let prepared = provider()
            .prepare(&content, &about(), Variant::plain(Platform::Ios))
            .unwrap();
        let req = provider()
            .request(
                &prepared,
                &Personal {
                    activity_token: Some("aabbccdd"),
                    ..Personal::default()
                },
                &ios,
                &access(),
                CREATED_AT,
            )
            .unwrap();
        assert_previewed(provider(), &prepared, CREATED_AT, &req, &req.body);
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(
            body["message"]["token"],
            "bk3RNwTe3H0:CI2k_HHwgIpoDKCIZvvDMExUdFQ3P1"
        );
        assert_eq!(body["message"]["apns"]["live_activity_token"], "aabbccdd");
        assert_eq!(
            body["message"]["apns"]["headers"]["apns-push-type"],
            "liveactivity"
        );
        assert_eq!(body["message"]["apns"]["payload"]["aps"]["event"], "update");
        assert_eq!(
            body["message"]["apns"]["payload"]["aps"]["content-state"],
            json!({ "status": "arriving" })
        );
    }

    #[test]
    fn renders_grouped_notification_for_android_and_apple() {
        let mut app = App::for_tests(testing::APP);
        app.grouping = Some(crate::config::GroupingConfig {
            window: Duration::from_secs(30),
            text: BTreeMap::from([
                ("en".into(), "{{ count }} new messages".into()),
                ("de".into(), "{{ count }} neue Nachrichten".into()),
            ]),
        });
        let fcm = Fcm::new(&app, app.fcm.as_ref().unwrap());
        let content = Content {
            title: Some("Original".into()),
            text: Some("Single message".into()),
            ..Content::default()
        };

        let android_var = Variant {
            platform: Platform::Android,
            language: Some("de".into()),
            grouped: Some(4),
            is_sealed: false,
        };
        let prepared = fcm.prepare(&content, &about(), android_var).unwrap();
        let (_, shared) = fcm.shared(&prepared, CREATED_AT);
        let body: Value = serde_json::from_slice(&shared).unwrap();
        assert_eq!(
            body["message"]["notification"],
            json!({ "body": "4 neue Nachrichten" })
        );
        assert_eq!(
            body["message"]["android"]["notification"]["tag"],
            about().replace_id.text()
        );

        let ios_var = Variant {
            platform: Platform::Ios,
            language: Some("en".into()),
            grouped: Some(4),
            is_sealed: false,
        };
        let prepared = fcm.prepare(&content, &about(), ios_var).unwrap();
        let (_, shared) = fcm.shared(&prepared, CREATED_AT);
        let body: Value = serde_json::from_slice(&shared).unwrap();
        assert_eq!(
            body["message"]["apns"]["payload"]["aps"]["alert"],
            json!({ "body": "4 new messages" })
        );
    }

    #[test]
    fn seals_android_and_apple_payloads_with_rfc8291_and_no_plaintext_on_wire() {
        use crate::{
            config::EncryptionConfig,
            crypto::{encryption::testing::device_key, envelope::testing::unseal},
            message::{Keys, decode_key},
        };

        let mut app = App::for_tests(testing::APP);
        app.encryption = Some(EncryptionConfig {
            neutral_text: std::collections::BTreeMap::from([(
                "en".into(),
                "You have a new message".into(),
            )]),
            required: true,
        });
        let fcm = Fcm::new(&app, app.fcm.as_ref().unwrap());
        let secret_text = "Confidential invoice 8822";
        let msg = content(json!({
            "title": "Invoice ready",
            "text": secret_text,
            "data": { "invoice": "inv-8822" },
        }));
        let auth = decode_key(Some(testing::WEB_PUSH_KEYS.1)).unwrap();
        let keys = Keys {
            p256dh: decode_key(Some(testing::WEB_PUSH_KEYS.0)).unwrap(),
            auth,
        };

        // Android: data-only message carrying sous_push.sealed + neutral.
        let mut android_dev = testing::device("ann", "pixel", testing::fcm("tok-1"));
        android_dev.encryption = Some(Box::new(keys.clone()));
        let prepared = fcm
            .prepare(
                &msg,
                &about(),
                Variant {
                    platform: Platform::Android,
                    language: None,
                    grouped: None,
                    is_sealed: true,
                },
            )
            .unwrap();
        let req = fcm
            .request(
                &prepared,
                &Personal::default(),
                &android_dev,
                &access(),
                CREATED_AT,
            )
            .unwrap();
        assert!(!String::from_utf8_lossy(&req.body).contains(secret_text));
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert!(body["message"].get("notification").is_none());
        let sous: Value =
            serde_json::from_str(body["message"]["data"]["sous_push"].as_str().unwrap()).unwrap();
        assert_eq!(sous["neutral"], "You have a new message");
        let decrypted = unseal(sous["sealed"].as_str().unwrap(), &device_key(), &auth).unwrap();
        let plain: Value = serde_json::from_slice(&decrypted).unwrap();
        assert_eq!(plain["text"], secret_text);

        // Apple through FCM: aps.mutable-content = 1 + neutral alert + sous_push.sealed.
        let mut apple_dev = testing::device("ann", "iphone", testing::fcm("tok-2"));
        apple_dev.platform = Platform::Ios;
        apple_dev.encryption = Some(Box::new(keys));
        let prepared = fcm
            .prepare(
                &msg,
                &about(),
                Variant {
                    platform: Platform::Ios,
                    language: None,
                    grouped: None,
                    is_sealed: true,
                },
            )
            .unwrap();
        let req = fcm
            .request(
                &prepared,
                &Personal::default(),
                &apple_dev,
                &access(),
                CREATED_AT,
            )
            .unwrap();
        assert!(!String::from_utf8_lossy(&req.body).contains(secret_text));
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let payload = &body["message"]["apns"]["payload"];
        assert_eq!(payload["aps"]["alert"]["body"], "You have a new message");
        assert_eq!(payload["aps"]["mutable-content"], 1);
        let decrypted = unseal(
            payload["sous_push"]["sealed"].as_str().unwrap(),
            &device_key(),
            &auth,
        )
        .unwrap();
        let plain: Value = serde_json::from_slice(&decrypted).unwrap();
        assert_eq!(plain["data"]["invoice"], "inv-8822");
    }
}
