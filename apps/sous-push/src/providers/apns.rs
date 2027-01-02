//! Apple Push Notification service.

use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, header::AUTHORIZATION};
use serde::Deserialize;
use uuid::{Builder, fmt::Hyphenated};

use crate::{
    config::{ApnsConfig, App},
    message::{Activity, ActivityEvent, Address, Content, Device, Environment},
    model::{MessageId, Millis, Platform, ProviderKind, Urgency, digest},
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

use super::{
    About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
    Provider, Scope, TargetKey, Variant, address_of, authority, check_limit, documented, header,
    json::{push_field, push_fields, push_i64, push_name, push_number},
    push_sous_push, unshared, words_of,
};

/// Bytes of a device push payload that Apple takes (including device Live Activities).
pub const LIMIT: usize = 4096;

/// Bytes of a Live Activity broadcast channel payload that Apple takes.
pub const BROADCAST_LIMIT: usize = 5120;

/// The scopes of the two environments in a [`TargetKey`].
pub const PRODUCTION: &str = "production";
pub const SANDBOX: &str = "sandbox";

const TOPIC: HeaderName = HeaderName::from_static("apns-topic");
const PUSH_TYPE: HeaderName = HeaderName::from_static("apns-push-type");
const PRIORITY: HeaderName = HeaderName::from_static("apns-priority");
const EXPIRATION: HeaderName = HeaderName::from_static("apns-expiration");
const COLLAPSE_ID: HeaderName = HeaderName::from_static("apns-collapse-id");
const ID: HeaderName = HeaderName::from_static("apns-id");
const CHANNEL_ID: HeaderName = HeaderName::from_static("apns-channel-id");
const REQUEST_ID: HeaderName = HeaderName::from_static("apns-request-id");

/// Words that Apple documents for an answer (device push and broadcast/channel push).
pub const WORDS: &[&str] = &[
    "BadCertificate",
    "BadCertificateEnvironment",
    "BadChannelId",
    "BadCollapseId",
    "BadDeviceToken",
    "BadEnvironmentKeyIdInToken",
    "BadExpirationDate",
    "BadMessageId",
    "BadPath",
    "BadPriority",
    "BadRequestParams",
    "BadRequestPayload",
    "BadTopic",
    "CannotCreateChannelConfig",
    "ChannelNotRegistered",
    "DeviceTokenNotForTopic",
    "DuplicateHeaders",
    "ExpiredProviderToken",
    "ExpiredToken",
    "FeatureNotEnabled",
    "Forbidden",
    "IdleTimeout",
    "InternalServerError",
    "InvalidProviderToken",
    "InvalidPushType",
    "MethodNotAllowed",
    "MissingChannelId",
    "MissingDeviceToken",
    "MissingProviderToken",
    "MissingPushType",
    "MissingTopic",
    "PayloadEmpty",
    "PayloadTooLarge",
    "Service Unavailable",
    "ServiceUnavailable",
    "Shutdown",
    "TooManyProviderTokenUpdates",
    "TooManyRequests",
    "TopicDisallowed",
    "TopicMismatch",
    "UnrelatedKeyIdInToken",
    "Unregistered",
];

pub struct Apns {
    bundle_id: Box<str>,
    topic: HeaderValue,
    macos_topic: HeaderValue,
    liveactivity_topic: HeaderValue,
    macos_liveactivity_topic: HeaderValue,
    retry_after: Duration,
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
    production: Target,
    sandbox: Target,
}

impl Apns {
    pub fn new(app: &App, config: &ApnsConfig) -> Self {
        let target = |scope: &str, url| Target {
            key: TargetKey {
                app: app.name.clone(),
                provider: ProviderKind::Apns,
                scope: scope.into(),
            },
            authority: authority(url),
            alpn: Alpn::H2,
            is_from_device: false,
            is_known_server: false,
            limits: ConnectionLimits {
                max_connections: config.max_connections.get() as usize,
                starts_with_one: true,
            },
        };
        Self {
            bundle_id: config.topic.clone(),
            topic: header(&config.topic),
            macos_topic: header(&config.macos_topic),
            liveactivity_topic: header(&format!("{}.push-type.liveactivity", config.topic)),
            macos_liveactivity_topic: header(&format!(
                "{}.push-type.liveactivity",
                config.macos_topic
            )),
            retry_after: config.retry_after,
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
            production: target(PRODUCTION, &config.url),
            sandbox: target(SANDBOX, &config.sandbox_url),
        }
    }
}

impl Provider for Apns {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Apns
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
            let body = activity_payload(content, about, activity);
            let size = body.len();
            let limit = if is_broadcast { BROADCAST_LIMIT } else { LIMIT };
            check_limit(size, limit)?;
            let mut headers = HeaderMap::with_capacity(6);
            headers.insert(PUSH_TYPE, HeaderValue::from_static("liveactivity"));
            headers.insert(PRIORITY, HeaderValue::from_static(priority(about.urgency)));
            if is_broadcast {
                let exp = if activity.stores == Some(0) {
                    0
                } else {
                    expiration(about)
                };
                headers.insert(EXPIRATION, unshared(exp.into()));
            } else {
                let topic = match variant.platform {
                    Platform::Macos => &self.macos_liveactivity_topic,
                    _ => &self.liveactivity_topic,
                };
                headers.insert(TOPIC, topic.clone());
                headers.insert(EXPIRATION, unshared(expiration(about).into()));
            }
            return Ok(Prepared {
                id: about.id,
                expires_at: about.expires_at,
                body: body.into(),
                insert_at: 0,
                headers,
                size,
                limit,
                sealed_plain: None,
            });
        }

        let is_silent = content
            .extras
            .as_deref()
            .is_some_and(|extras| extras.is_silent);
        let grouped_body = variant
            .grouped
            .map(|count| self.grouped_text.render(variant.language.as_deref(), count));
        let (body, insert_at, sealed_plain, sealed_len) = if variant.is_sealed && !is_silent {
            let (plain, field_len) = crate::sealing::prepare_sealed(
                content,
                variant.language.as_deref(),
                grouped_body.as_deref(),
                false,
            )?;
            let neutral = self.neutral_text.text(variant.language.as_deref());
            let (body, insert_at) = sealed_payload_with_insert(about, neutral);
            (body, insert_at, plain, field_len)
        } else {
            let (body, insert_at) = payload_with_insert(
                content,
                about,
                variant.language.as_deref(),
                grouped_body.as_deref(),
                self.needed.runs_code,
            );
            (body, insert_at, None, 0)
        };
        let size = body.len() + self.needed.token_len + sealed_len;
        check_limit(size, LIMIT)?;
        let topic = match variant.platform {
            Platform::Macos => &self.macos_topic,
            _ => &self.topic,
        };
        let (push_type, apns_priority) = if is_silent {
            ("background", "5")
        } else {
            ("alert", priority(about.urgency))
        };
        let mut headers = HeaderMap::with_capacity(8);
        headers.insert(TOPIC, topic.clone());
        headers.insert(PUSH_TYPE, HeaderValue::from_static(push_type));
        headers.insert(PRIORITY, HeaderValue::from_static(apns_priority));
        headers.insert(EXPIRATION, unshared(expiration(about).into()));
        headers.insert(COLLAPSE_ID, unshared(header(&about.replace_id.text())));
        Ok(Prepared {
            id: about.id,
            expires_at: about.expires_at,
            body: body.into(),
            insert_at,
            headers,
            size,
            limit: LIMIT,
            sealed_plain,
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
        let Address::Apns { token, .. } = address_of(device)? else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        let mut headers = prepared.headers.clone();
        headers.insert(AUTHORIZATION, access.authorization.clone());
        if !prepared.headers.contains_key(TOPIC) {
            // Broadcast Live Activity push: `/4/broadcasts/apps/<bundle_id>` with `apns-channel-id`.
            let path = ["/4/broadcasts/apps/", &self.bundle_id].concat();
            let channel_header =
                HeaderValue::from_str(token).map_err(|_| Reason::AddressInvalid)?;
            headers.insert(CHANNEL_ID, unshared(channel_header));
            headers.insert(REQUEST_ID, unshared(request_id(prepared.id, device)));
            return Ok(PushRequest {
                path: path.try_into().map_err(|_| Reason::RequestRefused)?,
                headers,
                body: prepared.body.clone(),
            });
        }
        let target_token = personal.activity_token.unwrap_or(token);
        let path = ["/3/device/", target_token].concat();
        headers.insert(ID, unshared(request_id(prepared.id, device)));
        let sealed = crate::sealing::seal_for_device(prepared, personal, device)?;
        let personal = Personal {
            sealed: sealed.as_deref(),
            ..*personal
        };
        let body = if prepared.insert_at > 0 {
            personal.write(&prepared.body, prepared.insert_at, false)
        } else {
            prepared.body.clone()
        };
        Ok(PushRequest {
            path: path.try_into().map_err(|_| Reason::AddressInvalid)?,
            headers,
            body,
        })
    }

    fn outcome(&self, answer: &Answer, _: &Device, _: Option<Millis>, now: Millis) -> Outcome {
        if answer.status.is_success() {
            return Outcome::Accepted { provider_id: None };
        }
        let error: ErrorBody = serde_json::from_slice(&answer.body).unwrap_or_default();
        let word = documented(WORDS, &error.reason);
        let words = words_of(word, answer);
        match (answer.status.as_u16(), word.unwrap_or_default()) {
            (410, "Unregistered" | "ExpiredToken") => Outcome::DeviceGone {
                valid_until: error.timestamp.filter(|at| *at > 0),
                answer: words,
            },
            (400, "BadDeviceToken") => Outcome::invalid(Reason::AddressInvalid, words),
            (400, "DeviceTokenNotForTopic") => Outcome::invalid(Reason::AddressOfOtherApp, words),
            (400, "BadTopic" | "TopicDisallowed" | "FeatureNotEnabled") => {
                Outcome::refused(Reason::TopicRefused, words)
            }
            (400, "ChannelNotRegistered") => Outcome::failed(Reason::ActivityUnknown, words),
            (400, "IdleTimeout") => Outcome::Again {
                reason: Reason::ConnectionClosed,
            },
            (
                400,
                "BadChannelId"
                | "BadCollapseId"
                | "BadExpirationDate"
                | "BadMessageId"
                | "BadPriority"
                | "BadRequestParams"
                | "BadRequestPayload"
                | "CannotCreateChannelConfig"
                | "DuplicateHeaders"
                | "InvalidPushType"
                | "MissingChannelId"
                | "MissingDeviceToken"
                | "MissingPushType"
                | "MissingTopic"
                | "PayloadEmpty",
            )
            | (404, "BadPath")
            | (405, _) => Outcome::failed(Reason::RequestRefused, words),
            (403, "TopicMismatch") => Outcome::refused(Reason::TopicRefused, words),
            (403, word) => Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer: words,
                needs_new_token: word == "ExpiredProviderToken",
            },
            (413, _) => Outcome::failed(Reason::PayloadTooLarge, words),
            (429, "TooManyProviderTokenUpdates") => {
                let wait = Backoff::fixed(Duration::from_mins(5)).as_asked(answer, now);
                Outcome::later(wait, Reason::CredentialsRefused, Scope::Target, words)
            }
            (429, _) => {
                let wait = Backoff::doubling(Duration::from_mins(1)).as_asked(answer, now);
                Outcome::later(wait, Reason::DeviceThrottled, Scope::Device, words)
            }
            (500.., _) => {
                let wait = Backoff::fixed(self.retry_after).as_asked(answer, now);
                Outcome::later(wait, Reason::ProviderUnavailable, Scope::Delivery, words)
            }
            _ => Outcome::failed(Reason::UnexpectedAnswer, words),
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        match address_of(device)? {
            Address::Apns { environment, .. } => Ok(match environment {
                Environment::Production => self.production.key.clone(),
                Environment::Sandbox => self.sandbox.key.clone(),
            }),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, key: &TargetKey) -> Target {
        if *key == self.sandbox.key {
            self.sandbox.clone()
        } else {
            self.production.clone()
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ErrorBody {
    reason: Box<str>,
    /// When Apple found that a token is not valid any more, in milliseconds.
    timestamp: Option<Millis>,
}

/// The JSON for an Apple Live Activity (start, update, end, or broadcast). FCM passes the same on
/// to Apple when sending via `apns.live_activity_token`.
pub fn activity_payload(content: &Content, about: &About<'_>, activity: &Activity) -> Vec<u8> {
    let mut body = Vec::with_capacity(content.size() + 256);
    body.extend_from_slice(br#"{"aps":{"#);
    push_i64(&mut body, "timestamp", about.id.created_at() / 1000);
    let event = match activity.event {
        ActivityEvent::Start => "start",
        ActivityEvent::Update => "update",
        ActivityEvent::End => "end",
    };
    push_field(&mut body, "event", event);
    if activity.event == ActivityEvent::Start {
        push_field(&mut body, "attributes-type", &activity.kind);
        if let Some(attributes) = &activity.attributes {
            push_name(&mut body, "attributes");
            body.extend_from_slice(attributes.get().as_bytes());
        }
        if let Some(channel_id) = &activity.channel {
            push_field(&mut body, "input-push-channel", channel_id);
        }
    }
    push_name(&mut body, "content-state");
    body.extend_from_slice(activity.state.get().as_bytes());
    let sound = content.extras.as_deref().and_then(|e| e.sound.as_deref());
    let has_alert = content.title.is_some() || content.text.is_some() || sound.is_some();
    if has_alert {
        push_name(&mut body, "alert");
        body.push(b'{');
        if let Some(title) = &content.title {
            push_field(&mut body, "title", title);
        }
        if let Some(text) = &content.text {
            push_field(&mut body, "body", text);
        }
        if let Some(sound) = sound {
            push_field(&mut body, "sound", sound);
        }
        body.push(b'}');
    }
    if let Some(stale_at) = activity.stale_at {
        push_i64(&mut body, "stale-date", stale_at / 1000);
    }
    if activity.event == ActivityEvent::End
        && let Some(dismiss_at) = activity.dismiss_at
    {
        push_i64(&mut body, "dismissal-date", dismiss_at / 1000);
    }
    body.push(b'}');
    push_name(&mut body, "sous_push");
    push_sous_push(&mut body, about.id, None, None, false, false, false);
    body.push(b'}');
    body
}

/// The outer JSON for a sealed Apple notification: neutral fallback text, `mutable-content: 1`
/// so the Notification Service Extension runs, and `sous_push` ready for `sealed`, `token` and
/// `clear`. No plaintext content or data appears outside `sous_push.sealed`.
pub fn sealed_payload_with_insert(about: &About<'_>, neutral_text: &str) -> (Vec<u8>, usize) {
    let mut body = Vec::with_capacity(neutral_text.len() + 200);
    body.extend_from_slice(br#"{"aps":{"alert":{"#);
    push_field(&mut body, "body", neutral_text);
    body.push(b'}');
    push_field(&mut body, "sound", "default");
    push_number(&mut body, "mutable-content", 1);
    let level = match about.urgency {
        Urgency::Low => "passive",
        Urgency::Normal => "active",
        Urgency::Urgent => "time-sensitive",
    };
    push_field(&mut body, "interruption-level", level);
    if let Some(category) = about.category {
        push_field(&mut body, "thread-id", category);
    }
    body.push(b'}');
    push_name(&mut body, "sous_push");
    let insert_at = push_sous_push(&mut body, about.id, None, None, false, false, false);
    body.push(b'}');
    (body, insert_at)
}

/// The JSON for an Apple device. FCM passes the same on to Apple.
#[cfg(test)]
pub fn payload(content: &Content, about: &About<'_>) -> Vec<u8> {
    payload_with_insert(content, about, None, None, false).0
}

pub fn payload_with_insert(
    content: &Content,
    about: &About<'_>,
    language: Option<&str>,
    grouped_body: Option<&str>,
    runs_code: bool,
) -> (Vec<u8>, usize) {
    let extras = content.extras.as_deref();
    let is_silent = extras.is_some_and(|extras| extras.is_silent);
    let mut body = Vec::with_capacity(content.size() + 320);
    if is_silent {
        body.extend_from_slice(br#"{"aps":{"content-available":1}"#);
        push_name(&mut body, "sous_push");
        let insert_at = push_sous_push(
            &mut body,
            about.id,
            content.link.as_deref(),
            extras,
            false,
            false,
            false,
        );
        if let Some(data) = &content.data {
            push_fields(&mut body, data);
        }
        body.push(b'}');
        return (body, insert_at);
    }

    body.extend_from_slice(br#"{"aps":{"alert":{"#);
    if let Some(grouped) = grouped_body {
        push_field(&mut body, "body", grouped);
    } else {
        let resolved = crate::templates::resolve_texts(content, language);
        let texts = [
            ("title", resolved.title),
            ("subtitle", resolved.subtitle),
            ("body", resolved.text),
        ];
        for (name, text) in texts {
            if let Some(text) = text {
                push_field(&mut body, name, text);
            }
        }
    }
    body.push(b'}');
    let sound = extras
        .and_then(|extras| extras.sound.as_deref())
        .unwrap_or("default");
    push_field(&mut body, "sound", sound);
    if let Some(badge) = extras.and_then(|extras| extras.badge) {
        push_number(&mut body, "badge", badge);
    }
    if runs_code || extras.is_some_and(|extras| extras.image.is_some()) {
        push_number(&mut body, "mutable-content", 1);
    }
    let level = match about.urgency {
        Urgency::Low => "passive",
        Urgency::Normal => "active",
        Urgency::Urgent => "time-sensitive",
    };
    push_field(&mut body, "interruption-level", level);
    if let Some(category) = about.category {
        push_field(&mut body, "thread-id", category);
    }
    if extras.is_some_and(|extras| !extras.actions.is_empty()) {
        let category = about.category.unwrap_or("sous_push");
        push_field(&mut body, "category", category);
    }
    body.push(b'}');
    push_name(&mut body, "sous_push");
    let insert_at = push_sous_push(
        &mut body,
        about.id,
        content.link.as_deref(),
        extras,
        true,
        true,
        false,
    );
    if let Some(data) = &content.data {
        push_fields(&mut body, data);
    }
    body.push(b'}');
    (body, insert_at)
}

/// `apns-priority`. With 5, Apple considers the battery of the device.
pub fn priority(urgency: Urgency) -> &'static str {
    match urgency {
        Urgency::Low => "5",
        Urgency::Normal | Urgency::Urgent => "10",
    }
}

/// `apns-expiration`, in seconds. With 0, Apple tries once and stores nothing, which is what a life of
/// 0 seconds asks for.
pub fn expiration(about: &About<'_>) -> i64 {
    let has_life = about.expires_at - about.id.created_at() >= 1000;
    if has_life { about.expires_at / 1000 } else { 0 }
}

/// A repeat has the same ID, and support staff can find a request of a story in the logs of Apple.
fn request_id(message: MessageId, device: &Device) -> HeaderValue {
    let hash = digest(&[&message.0, device.user.as_bytes(), device.id.as_bytes()]);
    let mut buffer = [0; Hyphenated::LENGTH];
    let id = Builder::from_custom_bytes(hash).into_uuid();
    header(id.hyphenated().encode_lower(&mut buffer))
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use serde_json::json;

    use super::*;
    use crate::{
        providers::testing::{
            CREATED_AT, about, access, answer, assert_hides, assert_previewed, content, head_of,
        },
        story::Words,
        testing::{self, APP},
    };

    fn provider() -> &'static Apns {
        static PROVIDER: LazyLock<Apns> = LazyLock::new(|| {
            let app = App::for_tests(APP);
            Apns::new(&app, app.apns.as_ref().unwrap())
        });
        &PROVIDER
    }

    fn phone() -> Device {
        testing::device(
            "ann",
            "phone",
            testing::apns("00fc13adff785122b4ad28809a3420982341241421"),
        )
    }

    fn request(content: &Content, about: &About<'_>, device: &Device) -> PushRequest {
        let provider = provider();
        let variant = Variant::plain(device.platform);
        let prepared = provider.prepare(content, about, variant).unwrap();
        assert_eq!(prepared.size, prepared.body.len());
        let request = provider
            .request(
                &prepared,
                &Personal::default(),
                device,
                &access(),
                CREATED_AT,
            )
            .unwrap();
        assert_previewed(provider, &prepared, CREATED_AT, &request, &request.body);
        request
    }

    fn body(request: &PushRequest) -> &str {
        str::from_utf8(&request.body).unwrap()
    }

    /// The headers are of <https://developer.apple.com/documentation/usernotifications/sending-notification-requests-to-apns>,
    /// the body is of <https://developer.apple.com/documentation/usernotifications/generating-a-remote-notification>.
    #[test]
    fn makes_a_request() {
        let content = content(json!({
            "title": "Your \"order\"",
            "subtitle": "Number 1042",
            "text": "It is on its way.\nToday.",
            "data": { "order": "1042", "name": "\u{fc}" },
            "link": "https://shop.example/orders/1042",
        }));
        let request = request(&content, &about(), &phone());
        assert_eq!(
            head_of(&request),
            [
                "POST /3/device/00fc13adff785122b4ad28809a3420982341241421",
                "apns-collapse-id: CWMFe_vx6q76TlnHhaequQ",
                "apns-expiration: 1798765200",
                "apns-id: 099c6b99-0229-8aeb-94e7-2a5fe4115ae4",
                "apns-priority: 10",
                "apns-push-type: alert",
                "apns-topic: com.example.shop",
                "authorization: Bearer fake",
            ]
        );
        let expected = concat!(
            r#"{"aps":{"alert":{"title":"Your \"order\"","subtitle":"Number 1042","#,
            r#""body":"It is on its way.\nToday."},"#,
            r#""sound":"default","interruption-level":"time-sensitive","thread-id":"orders"},"#,
            r#""sous_push":{"id":"msg_01a2ce8bd40070008000000000000001","#,
            r#""link":"https://shop.example/orders/1042"},"#,
            r#""name":"ü","order":"1042"}"#,
        );
        assert_eq!(body(&request), expected);
    }

    #[test]
    fn leaves_out_what_a_message_does_not_have() {
        let about = About {
            replace_id: about().id.into(),
            urgency: Urgency::Low,
            category: None,
            expires_at: CREATED_AT,
            ..about()
        };
        let mut mac = phone();
        mac.platform = Platform::Macos;
        let request = request(&content(json!({ "text": "Hello" })), &about, &mac);
        let head = head_of(&request);
        for line in [
            "apns-collapse-id: AaLOi9QAcACAAAAAAAAAAQ",
            "apns-expiration: 0",
            "apns-priority: 5",
            "apns-topic: com.example.shop.mac",
        ] {
            assert!(head.iter().any(|header| header == line), "{line} {head:?}");
        }
        let expected = concat!(
            r#"{"aps":{"alert":{"body":"Hello"},"sound":"default","interruption-level":"passive"},"#,
            r#""sous_push":{"id":"msg_01a2ce8bd40070008000000000000001"}}"#,
        );
        assert_eq!(body(&request), expected);
    }

    #[test]
    fn each_device_has_a_request_id_of_its_own() {
        let message = about().id;
        let mut tablet = phone();
        tablet.id = "tablet".into();
        let id = request_id(message, &phone());
        assert_eq!(request_id(message, &phone()), id);
        assert_ne!(request_id(message, &tablet), id);
        assert_ne!(request_id(message.nth(1), &phone()), id);
    }

    /// Other values would push these out of the small header table of Apple.
    #[test]
    fn only_shared_headers_are_indexed() {
        let request = request(&content(json!({ "text": "Hello" })), &about(), &phone());
        let mut indexed: Vec<_> = request
            .headers
            .iter()
            .filter(|(name, value)| *name != AUTHORIZATION && !value.is_sensitive())
            .map(|(name, _)| name.as_str())
            .collect();
        indexed.sort_unstable();
        let expected = ["apns-priority", "apns-push-type", "apns-topic"];
        assert_eq!(indexed, expected);
    }

    #[test]
    fn a_payload_has_at_most_4096_bytes() {
        let prepare = |length| {
            let content = content(json!({ "text": "\u{fc}".repeat(length / 2) }));
            let variant = Variant::plain(Platform::Ios);
            provider().prepare(&content, &about(), variant)
        };
        let frame = prepare(0).unwrap().size;
        let largest = 4096 - frame;
        assert_eq!(largest % 2, 0, "the test needs an even number of bytes");
        assert_eq!(prepare(largest).unwrap().size, 4096);
        let refusal = prepare(largest + 2).err().unwrap();
        assert_eq!(refusal.reason, Reason::PayloadTooLarge);
        assert_eq!(refusal.size, Some((4098, 4096)));
    }

    #[test]
    fn each_environment_is_a_target() {
        let provider = provider();
        let mut tester = phone();
        tester.address = Some(Address::Apns {
            token: "aa".into(),
            environment: Environment::Sandbox,
        });
        for (device, scope, host) in [
            (phone(), PRODUCTION, "api.push.apple.com"),
            (tester, SANDBOX, "api.sandbox.push.apple.com"),
        ] {
            let key = provider.target(&device).unwrap();
            assert_eq!(&*key.scope, scope);
            let target = provider.connection_to(&key);
            assert_eq!((target.key, target.authority.as_str()), (key, host));
            assert_eq!(target.alpn, Alpn::H2);
            assert!(target.limits.starts_with_one && !target.is_from_device);
        }
    }

    #[test]
    fn refuses_a_device_without_an_address_for_it() {
        let provider = provider();
        let mut removed = phone();
        removed.address = None;
        let other = testing::device("ann", "phone", testing::fcm("a"));
        for (device, reason) in [
            (removed, Reason::DeviceRemoved),
            (other, Reason::ProviderNotConfigured),
        ] {
            assert_eq!(provider.target(&device), Err(reason.into()));
            let content = content(json!({ "text": "Hello" }));
            let variant = Variant::plain(Platform::Ios);
            let prepared = provider.prepare(&content, &about(), variant).unwrap();
            let request = provider.request(
                &prepared,
                &Personal::default(),
                &device,
                &access(),
                CREATED_AT,
            );
            assert_eq!(request.unwrap_err(), reason.into());
        }
    }

    /// Without a usable time, the one of the request decides, as for the other providers.
    #[test]
    fn a_device_is_gone_also_when_the_time_is_empty() {
        for timestamp in ["", r#","timestamp":0"#, r#","timestamp":-1"#] {
            let body = format!(r#"{{"reason":"Unregistered"{timestamp}}}"#);
            let expected = Outcome::DeviceGone {
                valid_until: None,
                answer: "Unregistered".into(),
            };
            assert_eq!(outcome(&answer(410, &[], body)), expected);
        }
    }

    fn outcome(answer: &Answer) -> Outcome {
        provider().outcome(answer, &phone(), None, CREATED_AT)
    }

    /// <https://developer.apple.com/documentation/usernotifications/handling-notification-responses-from-apns>
    #[test]
    fn knows_what_an_answer_means() {
        let failed = |reason| move |word| Outcome::failed(reason, word);
        let invalid = |reason| move |word| Outcome::invalid(reason, word);
        let refused = |reason, needs_new_token| {
            move |answer| Outcome::Refused {
                reason,
                answer,
                needs_new_token,
            }
        };
        let gone = |answer| Outcome::DeviceGone {
            valid_until: Some(1_798_700_000_000),
            answer,
        };
        let again = |_| Outcome::Again {
            reason: Reason::ConnectionClosed,
        };
        let later =
            |wait: Backoff, reason, scope| move |word| Outcome::later(wait, reason, scope, word);
        let device_throttled = later(
            Backoff::doubling(Duration::from_secs(60)),
            Reason::DeviceThrottled,
            Scope::Device,
        );
        let too_many_updates = later(
            Backoff::fixed(Duration::from_secs(300)),
            Reason::CredentialsRefused,
            Scope::Target,
        );
        let unavailable = later(
            Backoff::fixed(Duration::from_secs(900)),
            Reason::ProviderUnavailable,
            Scope::Delivery,
        );
        type Row<'a> = (u16, &'static str, &'a dyn Fn(Words) -> Outcome);
        let rows: &[Row] = &[
            (410, "Unregistered", &gone),
            (410, "ExpiredToken", &gone),
            (400, "BadDeviceToken", &invalid(Reason::AddressInvalid)),
            (
                400,
                "DeviceTokenNotForTopic",
                &invalid(Reason::AddressOfOtherApp),
            ),
            (400, "BadTopic", &refused(Reason::TopicRefused, false)),
            (
                400,
                "TopicDisallowed",
                &refused(Reason::TopicRefused, false),
            ),
            (
                400,
                "FeatureNotEnabled",
                &refused(Reason::TopicRefused, false),
            ),
            (
                400,
                "ChannelNotRegistered",
                &failed(Reason::ActivityUnknown),
            ),
            (400, "BadChannelId", &failed(Reason::RequestRefused)),
            (400, "BadCollapseId", &failed(Reason::RequestRefused)),
            (400, "BadExpirationDate", &failed(Reason::RequestRefused)),
            (400, "BadMessageId", &failed(Reason::RequestRefused)),
            (400, "BadPriority", &failed(Reason::RequestRefused)),
            (400, "BadRequestParams", &failed(Reason::RequestRefused)),
            (400, "BadRequestPayload", &failed(Reason::RequestRefused)),
            (
                400,
                "CannotCreateChannelConfig",
                &failed(Reason::RequestRefused),
            ),
            (400, "DuplicateHeaders", &failed(Reason::RequestRefused)),
            (400, "InvalidPushType", &failed(Reason::RequestRefused)),
            (400, "MissingChannelId", &failed(Reason::RequestRefused)),
            (400, "MissingDeviceToken", &failed(Reason::RequestRefused)),
            (400, "MissingPushType", &failed(Reason::RequestRefused)),
            (400, "MissingTopic", &failed(Reason::RequestRefused)),
            (400, "PayloadEmpty", &failed(Reason::RequestRefused)),
            (404, "BadPath", &failed(Reason::RequestRefused)),
            (405, "MethodNotAllowed", &failed(Reason::RequestRefused)),
            (400, "IdleTimeout", &again),
            (403, "TopicMismatch", &refused(Reason::TopicRefused, false)),
            (
                403,
                "ExpiredProviderToken",
                &refused(Reason::CredentialsRefused, true),
            ),
            (
                403,
                "InvalidProviderToken",
                &refused(Reason::CredentialsRefused, false),
            ),
            (
                403,
                "MissingProviderToken",
                &refused(Reason::CredentialsRefused, false),
            ),
            (
                403,
                "Forbidden",
                &refused(Reason::CredentialsRefused, false),
            ),
            (
                403,
                "BadCertificate",
                &refused(Reason::CredentialsRefused, false),
            ),
            (
                403,
                "BadCertificateEnvironment",
                &refused(Reason::CredentialsRefused, false),
            ),
            (
                403,
                "BadEnvironmentKeyIdInToken",
                &refused(Reason::CredentialsRefused, false),
            ),
            (
                403,
                "UnrelatedKeyIdInToken",
                &refused(Reason::CredentialsRefused, false),
            ),
            (413, "PayloadTooLarge", &failed(Reason::PayloadTooLarge)),
            (429, "TooManyRequests", &device_throttled),
            (429, "TooManyProviderTokenUpdates", &too_many_updates),
            (500, "InternalServerError", &unavailable),
            (503, "ServiceUnavailable", &unavailable),
            (503, "Service Unavailable", &unavailable),
            (503, "Shutdown", &unavailable),
        ];
        for (status, reason, expected) in rows {
            let body = json!({ "reason": reason, "timestamp": 1_798_700_000_000_i64 });
            let answer = answer(*status, &[], body.to_string());
            assert_eq!(
                outcome(&answer),
                expected((*reason).into()),
                "{status} {reason}"
            );
        }
        let documented: Vec<_> = rows.iter().map(|(_, reason, _)| *reason).collect();
        assert!(WORDS.iter().all(|word| documented.contains(word)));
    }

    #[test]
    fn decides_by_the_status_without_a_known_reason() {
        let accepted = Outcome::Accepted { provider_id: None };
        assert_eq!(outcome(&answer(200, &[], "")), accepted);
        // A device is only removed with a reason that Apple documents.
        for (status, reason) in [
            (300, Reason::UnexpectedAnswer),
            (400, Reason::UnexpectedAnswer),
            (404, Reason::UnexpectedAnswer),
            (410, Reason::UnexpectedAnswer),
            (405, Reason::RequestRefused),
            (413, Reason::PayloadTooLarge),
        ] {
            let expected = Outcome::failed(reason, format!("status {status}").into());
            for body in ["", "<html>", "{}", r#"{"reason":"New"}"#, r#"{"reason":1}"#] {
                assert_eq!(
                    outcome(&answer(status, &[], body)),
                    expected,
                    "{status} {body}"
                );
            }
        }
        for status in [403, 429, 502] {
            let outcome = outcome(&answer(status, &[], ""));
            let is_expected = match status {
                403 => matches!(
                    outcome,
                    Outcome::Refused {
                        needs_new_token: false,
                        ..
                    }
                ),
                429 => matches!(
                    outcome,
                    Outcome::Later {
                        scope: Scope::Device,
                        ..
                    }
                ),
                _ => matches!(
                    outcome,
                    Outcome::Later {
                        scope: Scope::Delivery,
                        ..
                    }
                ),
            };
            assert!(is_expected, "{status}: {outcome:?}");
        }
    }

    #[test]
    fn waits_as_long_as_apple_asks() {
        for (status, reason) in [(503, "Shutdown"), (429, "TooManyRequests")] {
            let body = json!({ "reason": reason }).to_string();
            let outcome = outcome(&answer(status, &[("retry-after", "7200")], body));
            assert!(
                matches!(outcome, Outcome::Later { wait: Backoff { at_least: Some(time), .. }, .. }
                    if time == Duration::from_secs(7200)),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn an_outcome_has_no_free_text() {
        let bodies = [
            "hunter2".to_owned(),
            json!({ "reason": "hunter2" }).to_string(),
            json!({ "reason": "Unregistered", "message": "hunter2" }).to_string(),
        ];
        assert_hides(provider(), &phone(), "hunter2", &bodies);
    }

    #[test]
    fn maps_rich_fields_for_apns() {
        use crate::message::{Action, Extras};

        let mut content = content(json!({
            "title": "Order ready",
            "text": "Pick it up now.",
            "link": "https://shop.example/orders/7",
        }));
        content.extras = Some(Box::new(Extras {
            image: Some("https://cdn.shop.example/order.png".into()),
            actions: vec![
                Action {
                    id: "open".into(),
                    title: "Open".into(),
                    link: Some("https://shop.example/orders/7/open".into()),
                },
                Action {
                    id: "dismiss".into(),
                    title: "Dismiss".into(),
                    link: None,
                },
            ],
            sound: Some("chime.caf".into()),
            badge: Some(3),
            ..Extras::default()
        }));
        let request = request(&content, &about(), &phone());
        let expected = json!({
            "aps": {
                "alert": { "title": "Order ready", "body": "Pick it up now." },
                "sound": "chime.caf",
                "badge": 3,
                "mutable-content": 1,
                "interruption-level": "time-sensitive",
                "thread-id": "orders",
                "category": "orders"
            },
            "sous_push": {
                "id": "msg_01a2ce8bd40070008000000000000001",
                "link": "https://shop.example/orders/7",
                "image": "https://cdn.shop.example/order.png",
                "actions": [
                    { "id": "open", "title": "Open", "link": "https://shop.example/orders/7/open" },
                    { "id": "dismiss", "title": "Dismiss" }
                ]
            }
        });
        let actual: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(request.headers["apns-push-type"], "alert");
        assert_eq!(request.headers["apns-priority"], "10");
    }

    #[test]
    fn maps_silent_update_with_clears_and_priority_5() {
        use crate::{message::Extras, model::ReplaceId};

        let clear_id = ReplaceId::of(&APP.into(), "chat-12");
        let mut content = content(json!({ "data": { "sync": "1" } }));
        content.extras = Some(Box::new(Extras {
            is_silent: true,
            clear: vec![clear_id],
            ..Extras::default()
        }));
        // Even for Urgent messages, Apple requires priority 5 for background pushes.
        let request = request(&content, &about(), &phone());
        assert_eq!(request.headers["apns-push-type"], "background");
        assert_eq!(request.headers["apns-priority"], "5");
        let actual: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            actual,
            json!({
                "aps": { "content-available": 1 },
                "sous_push": {
                    "id": "msg_01a2ce8bd40070008000000000000001",
                    "clear": [clear_id.text()]
                },
                "sync": "1"
            })
        );
    }

    #[test]
    fn selects_rendered_translation_for_variant_language() {
        use std::collections::BTreeMap;

        use crate::message::{Extras, Texts};

        let content = Content {
            extras: Some(Box::new(Extras {
                translations: BTreeMap::from([
                    (
                        "en".into(),
                        Texts {
                            title: Some("Hello".into()),
                            subtitle: None,
                            text: Some("World".into()),
                        },
                    ),
                    (
                        "de".into(),
                        Texts {
                            title: Some("Hallo".into()),
                            subtitle: Some("Untertitel".into()),
                            text: Some("Welt".into()),
                        },
                    ),
                ]),
                fallback_language: Some("en".into()),
                ..Extras::default()
            })),
            ..Content::default()
        };
        let variant = Variant {
            platform: Platform::Ios,
            language: Some("de".into()),
            grouped: None,
            is_sealed: false,
        };
        let prepared = provider().prepare(&content, &about(), variant).unwrap();
        let actual: serde_json::Value = serde_json::from_slice(&prepared.body).unwrap();
        assert_eq!(
            actual["aps"]["alert"],
            json!({ "title": "Hallo", "subtitle": "Untertitel", "body": "Welt" })
        );
    }

    #[test]
    fn builds_live_activity_start_and_broadcast_requests() {
        use crate::message::{Activity, ActivityEvent, Extras};
        use serde_json::value::RawValue;

        let start = Content {
            title: Some("Order placed".into()),
            text: Some("Preparing your order".into()),
            extras: Some(Box::new(Extras {
                sound: Some("default".into()),
                activity: Some(Activity {
                    event: ActivityEvent::Start,
                    kind: "DeliveryAttributes".into(),
                    name: "order-7".into(),
                    channel: Some("Y2hhbm5lbC0x".into()),
                    stores: None,
                    attributes: Some(RawValue::from_string(r#"{"orderId":"7"}"#.into()).unwrap()),
                    state: RawValue::from_string(r#"{"status":"preparing"}"#.into()).unwrap(),
                    stale_at: Some(CREATED_AT + 3_600_000),
                    dismiss_at: None,
                }),
                ..Extras::default()
            })),
            ..Content::default()
        };
        let prepared = provider()
            .prepare(&start, &about(), Variant::plain(Platform::Ios))
            .unwrap();
        assert_eq!(prepared.limit, LIMIT);
        let req = provider()
            .request(
                &prepared,
                &Personal {
                    activity_token: Some("deadbeef"),
                    ..Personal::default()
                },
                &phone(),
                &access(),
                CREATED_AT,
            )
            .unwrap();
        assert_previewed(provider(), &prepared, CREATED_AT, &req, &req.body);
        assert_eq!(req.path.as_str(), "/3/device/deadbeef");
        assert_eq!(req.headers["apns-push-type"], "liveactivity");
        assert_eq!(
            req.headers["apns-topic"],
            "com.example.shop.push-type.liveactivity"
        );
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["aps"]["event"], "start");
        assert_eq!(body["aps"]["attributes-type"], "DeliveryAttributes");
        assert_eq!(body["aps"]["attributes"], json!({ "orderId": "7" }));
        assert_eq!(body["aps"]["input-push-channel"], "Y2hhbm5lbC0x");
        assert_eq!(
            body["aps"]["content-state"],
            json!({ "status": "preparing" })
        );
        assert_eq!(
            body["aps"]["alert"],
            json!({ "title": "Order placed", "body": "Preparing your order", "sound": "default" })
        );

        // Broadcast update with stores == 0 forces apns-expiration: 0 and allows 5,120 bytes.
        let large_state = format!(r#"{{"pad":"{}"}}"#, "x".repeat(4500));
        let broadcast = Content {
            extras: Some(Box::new(Extras {
                activity: Some(Activity {
                    event: ActivityEvent::Update,
                    kind: "".into(),
                    name: "game-42".into(),
                    channel: Some("Y2hhbm5lbC0x".into()),
                    stores: Some(0),
                    attributes: None,
                    state: RawValue::from_string(large_state).unwrap(),
                    stale_at: None,
                    dismiss_at: None,
                }),
                ..Extras::default()
            })),
            ..Content::default()
        };
        let prepared = provider()
            .prepare(&broadcast, &about(), Variant::plain(Platform::Ios))
            .unwrap();
        assert_eq!(prepared.limit, BROADCAST_LIMIT);
        assert!(prepared.size > LIMIT && prepared.size <= BROADCAST_LIMIT);
        let channel_device = testing::device("", "game-42", testing::apns("Y2hhbm5lbC0x"));
        let req = provider()
            .request(
                &prepared,
                &Personal::default(),
                &channel_device,
                &access(),
                CREATED_AT,
            )
            .unwrap();
        assert_previewed(provider(), &prepared, CREATED_AT, &req, &req.body);
        assert_eq!(req.path.as_str(), "/4/broadcasts/apps/com.example.shop");
        assert!(!req.headers.contains_key("apns-topic"));
        assert_eq!(req.headers["apns-channel-id"], "Y2hhbm5lbC0x");
        assert_eq!(req.headers["apns-push-type"], "liveactivity");
        assert_eq!(req.headers["apns-expiration"], "0");
        assert!(req.headers.contains_key("apns-request-id"));
    }

    #[test]
    fn renders_grouped_notification_in_device_language() {
        let mut app = App::for_tests(testing::APP);
        app.grouping = Some(crate::config::GroupingConfig {
            window: Duration::from_secs(30),
            text: std::collections::BTreeMap::from([
                ("en".into(), "{{ count }} new messages".into()),
                ("de".into(), "{{ count }} neue Nachrichten".into()),
            ]),
        });
        let apns = Apns::new(&app, app.apns.as_ref().unwrap());
        let content = Content {
            title: Some("Original".into()),
            text: Some("Single message".into()),
            ..Content::default()
        };
        let variant = Variant {
            platform: Platform::Ios,
            language: Some("de".into()),
            grouped: Some(5),
            is_sealed: false,
        };
        let prepared = apns.prepare(&content, &about(), variant).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&prepared.body).unwrap();
        assert_eq!(
            body["aps"]["alert"],
            json!({ "body": "5 neue Nachrichten" })
        );
        assert_eq!(
            prepared.headers["apns-collapse-id"],
            about().replace_id.text().as_str()
        );
    }

    #[test]
    fn seals_payload_with_rfc8291_neutral_fallback_and_no_plaintext_on_wire() {
        use crate::{
            config::EncryptionConfig,
            crypto::{encryption::testing::device_key, envelope::testing::unseal},
            message::{Keys, decode_key},
        };

        let mut app = App::for_tests(testing::APP);
        app.encryption = Some(EncryptionConfig {
            neutral_text: std::collections::BTreeMap::from([
                ("en".into(), "You have a new message".into()),
                ("de".into(), "Neue Nachricht".into()),
            ]),
            required: true,
        });
        let apns = Apns::new(&app, app.apns.as_ref().unwrap());
        let secret_text = "Confidential diagnosis 9911";
        let msg = content(json!({
            "title": "Private alert",
            "text": secret_text,
            "data": { "patient": "secret-id" },
        }));
        let variant = Variant {
            platform: Platform::Ios,
            language: Some("de".into()),
            grouped: None,
            is_sealed: true,
        };
        let prepared = apns.prepare(&msg, &about(), variant).unwrap();
        let mut dev = testing::device("ann", "iphone", testing::apns("aabb"));
        let auth = decode_key(Some(testing::WEB_PUSH_KEYS.1)).unwrap();
        dev.encryption = Some(Box::new(Keys {
            p256dh: decode_key(Some(testing::WEB_PUSH_KEYS.0)).unwrap(),
            auth,
        }));
        let req = apns
            .request(&prepared, &Personal::default(), &dev, &access(), CREATED_AT)
            .unwrap();
        assert_eq!(req.body.len(), prepared.size);
        assert!(!String::from_utf8_lossy(&req.body).contains(secret_text));
        assert!(!String::from_utf8_lossy(&req.body).contains("secret-id"));

        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["aps"]["alert"]["body"], "Neue Nachricht");
        assert_eq!(body["aps"]["mutable-content"], 1);
        let sealed = body["sous_push"]["sealed"].as_str().unwrap();
        let decrypted = unseal(sealed, &device_key(), &auth).unwrap();
        let plain: serde_json::Value = serde_json::from_slice(&decrypted).unwrap();
        assert_eq!(plain["title"], "Private alert");
        assert_eq!(plain["text"], secret_text);
        assert_eq!(plain["data"]["patient"], "secret-id");
    }

    #[test]
    fn non_ascii_broadcast_channel_id_returns_error_instead_of_panicking() {
        let app = App::for_tests(testing::APP);
        let apns = Apns::new(&app, app.apns.as_ref().unwrap());
        let state = serde_json::value::RawValue::from_string(r#"{"score":1}"#.into()).unwrap();
        let msg = Content {
            extras: Some(Box::new(crate::message::Extras {
                activity: Some(Activity {
                    event: ActivityEvent::Update,
                    kind: "".into(),
                    name: "game-1".into(),
                    channel: Some("valid-channel".into()),
                    stores: Some(1),
                    attributes: None,
                    state,
                    stale_at: None,
                    dismiss_at: None,
                }),
                ..crate::message::Extras::default()
            })),
            ..Content::default()
        };
        let prepared = apns
            .prepare(&msg, &about(), Variant::plain(Platform::Ios))
            .unwrap();
        let bad_channel = testing::device("", "game-1", testing::apns("bad-channel-\u{00e9}"));
        let err = apns
            .request(
                &prepared,
                &Personal::default(),
                &bad_channel,
                &access(),
                CREATED_AT,
            )
            .unwrap_err();
        assert_eq!(err.reason, Reason::AddressInvalid);
    }
}
