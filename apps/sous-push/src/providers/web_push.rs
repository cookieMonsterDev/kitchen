//! Web Push: RFC 8030, 8291 and 8292, with the declarative format of W3C.

use std::{borrow::Cow, collections::BTreeSet, time::Duration};

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use bytes::Bytes;
use http::{
    HeaderMap, HeaderName, HeaderValue, Uri,
    header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE},
    uri::PathAndQuery,
};
use reqwest::Url;
use serde::Deserialize;

use crate::{
    config::{App, WebPushConfig},
    crypto::encryption::{DeviceKeys, OVERHEAD, encrypt, encrypt_aesgcm},
    message::{Address, Content, Device, Origin, WebPushEncoding},
    model::{AppName, Millis, ProviderKind, Urgency, millis},
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

use super::{
    About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
    Provider, Scope, TargetKey, Variant, address_of, check_limit, header,
    json::{push_field, push_fields, push_name},
    push_sous_push, seconds_left, text_with_subtitle_of, unshared, words_of,
};

/// Bytes of content, because push services take 4096 bytes with the encryption.
const LIMIT: usize = 4096 - OVERHEAD;

/// Users choose the host, so one target must not take many connections.
const MAX_CONNECTIONS: usize = 2;

/// Operator-configured UnifiedPush servers (`known_servers`) may speak HTTP/1.1 and carry many
/// users, so they get up to 8 connections.
const MAX_KNOWN_CONNECTIONS: usize = 8;

/// A push server that is not known and accepted a message in this time also knows which endpoints
/// exist.
const TRUST_TIME: Duration = Duration::from_mins(10);

const TTL: HeaderName = HeaderName::from_static("ttl");
const URGENCY: HeaderName = HeaderName::from_static("urgency");
const TOPIC: HeaderName = HeaderName::from_static("topic");
const ENCRYPTION: HeaderName = HeaderName::from_static("encryption");
const CRYPTO_KEY: HeaderName = HeaderName::from_static("crypto-key");

pub struct WebPush {
    app: AppName,
    default_link: Option<Box<str>>,
    /// The public ones of the app.
    vapid_keys: Vec<[u8; 65]>,
    /// Operator-configured UnifiedPush server origins exempt from the 16-place stranger cap.
    known_servers: BTreeSet<Box<str>>,
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
}

impl WebPush {
    pub fn new(app: &App, config: &WebPushConfig) -> Self {
        Self {
            app: app.name.clone(),
            default_link: config.default_link.clone(),
            vapid_keys: config.keys.iter().map(|key| key.public_key()).collect(),
            known_servers: app
                .unified_push
                .as_ref()
                .map(|unified| unified.known_servers.clone())
                .unwrap_or_default(),
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
        }
    }

    /// Declarative Web Push JSON for a backend-sealed passthrough message: neutral title,
    /// `mutable: true` so the service worker decrypts `notification.data.sous_push.sealed`, and
    /// outer transport encryption still runs in [`WebPush::request`].
    fn declaration_sealed(&self, about: &About<'_>, language: Option<&str>) -> (Vec<u8>, usize) {
        let neutral = self.neutral_text.text(language);
        let mut body = Vec::with_capacity(neutral.len() + 240);
        body.extend_from_slice(br#"{"web_push":8030,"notification":{"#);
        push_field(&mut body, "title", neutral);
        if let Some(link) = self.default_link.as_deref() {
            push_field(&mut body, "navigate", link);
        }
        if let Some(lang) = language {
            push_field(&mut body, "lang", lang);
        }
        push_field(&mut body, "tag", &about.replace_id.text());
        push_name(&mut body, "data");
        body.push(b'{');
        push_name(&mut body, "sous_push");
        let insert_at = push_sous_push(&mut body, about.id, None, None, false, false, false);
        body.extend_from_slice(br#"}},"mutable":true}"#);
        (body, insert_at)
    }

    /// The JSON that browsers show themselves, or hand to the service worker of the site. The format
    /// needs a title.
    fn declaration(
        &self,
        content: &Content,
        about: &About<'_>,
        language: Option<&str>,
        grouped_body: Option<&str>,
    ) -> (Vec<u8>, usize) {
        let extras = content.extras.as_deref();
        let (title, text) = if let Some(grouped) = grouped_body {
            (grouped, None)
        } else {
            let resolved = crate::templates::resolve_texts(content, language);
            let [title, subtitle, text] = [resolved.title, resolved.subtitle, resolved.text]
                .map(|text| text.filter(|text| !text.is_empty()));
            match (title, subtitle) {
                (Some(title), _) => (
                    title,
                    text_with_subtitle_of(resolved.subtitle, resolved.text),
                ),
                (None, Some(subtitle)) => (subtitle, text.map(Cow::Borrowed)),
                (None, None) => (text.unwrap_or_default(), None),
            }
        };
        let navigate = content.link.as_deref().or(self.default_link.as_deref());
        let mut body = Vec::with_capacity(content.size() + 320);
        body.extend_from_slice(br#"{"web_push":8030,"notification":{"#);
        push_field(&mut body, "title", title);
        if let Some(text) = text {
            push_field(&mut body, "body", &text);
        }
        if let Some(link) = navigate {
            push_field(&mut body, "navigate", link);
        }
        if let Some(lang) = language {
            push_field(&mut body, "lang", lang);
        }
        push_field(&mut body, "tag", &about.replace_id.text());
        if let Some(image) = extras.and_then(|extras| extras.image.as_deref()) {
            push_field(&mut body, "image", image);
        }
        if let Some(actions) = extras
            .map(|extras| &extras.actions)
            .filter(|list| !list.is_empty())
        {
            push_name(&mut body, "actions");
            body.push(b'[');
            for (index, action) in actions.iter().enumerate() {
                if index > 0 {
                    body.push(b',');
                }
                body.push(b'{');
                push_field(&mut body, "action", &action.id);
                push_field(&mut body, "title", &action.title);
                let action_nav = action
                    .link
                    .as_deref()
                    .filter(|link| link.starts_with("https://"))
                    .or(navigate);
                if let Some(link) = action_nav {
                    push_field(&mut body, "navigate", link);
                }
                body.push(b'}');
            }
            body.push(b']');
        }
        push_name(&mut body, "data");
        body.push(b'{');
        push_name(&mut body, "sous_push");
        let insert_at = push_sous_push(&mut body, about.id, None, extras, false, false, false);
        if let Some(data) = &content.data {
            push_fields(&mut body, data);
        }
        body.extend_from_slice(b"}}");
        // The service worker or UnifiedPush receiver sees the data before showing a notification.
        if content.data.is_some()
            || self.needed.runs_code
            || extras.is_some_and(|extras| extras.confirm.is_some())
        {
            body.extend_from_slice(br#","mutable":true"#);
        }
        body.push(b'}');
        (body, insert_at)
    }
}

impl Provider for WebPush {
    fn kind(&self) -> ProviderKind {
        ProviderKind::WebPush
    }

    fn prepare(
        &self,
        content: &Content,
        about: &About<'_>,
        variant: Variant,
    ) -> Result<Prepared, Refusal> {
        if content
            .extras
            .as_deref()
            .is_some_and(|extras| extras.is_silent)
        {
            return Err(Reason::NotSupported.into());
        }
        let grouped_body = variant
            .grouped
            .map(|count| self.grouped_text.render(variant.language.as_deref(), count));
        let (body, insert_at, sealed_len) = if variant.is_sealed && content.is_backend_sealed() {
            let (body, insert_at) = self.declaration_sealed(about, variant.language.as_deref());
            let sealed_len = crate::sealing::sealed_field_len(
                crate::sealing::max_backend_sealed_len(content, false),
                false,
            );
            (body, insert_at, sealed_len)
        } else {
            let (body, insert_at) = self.declaration(
                content,
                about,
                variant.language.as_deref(),
                grouped_body.as_deref(),
            );
            (body, insert_at, 0)
        };
        let size = body.len() + self.needed.token_len + sealed_len;
        check_limit(size, LIMIT)?;
        let urgency = match about.urgency {
            Urgency::Low => "low",
            Urgency::Normal => "normal",
            Urgency::Urgent => "high",
        };
        let octets = HeaderValue::from_static("application/octet-stream");
        let mut headers = HeaderMap::with_capacity(8);
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("aes128gcm"));
        headers.insert(CONTENT_TYPE, octets);
        headers.insert(URGENCY, HeaderValue::from_static(urgency));
        headers.insert(TOPIC, unshared(header(&about.replace_id.text())));
        Ok(Prepared {
            id: about.id,
            expires_at: about.expires_at,
            body: body.into(),
            insert_at,
            headers,
            size,
            limit: LIMIT,
            sealed_plain: None,
        })
    }

    fn shared(&self, prepared: &Prepared, now: Millis) -> (HeaderMap, Bytes) {
        let mut headers = prepared.headers.clone();
        headers.insert(TTL, seconds_left(prepared.expires_at, now).into());
        (headers, prepared.body.clone())
    }

    fn request(
        &self,
        prepared: &Prepared,
        personal: &Personal<'_>,
        device: &Device,
        access: &Access,
        now: Millis,
    ) -> Result<PushRequest, Refusal> {
        let Address::WebPush {
            endpoint,
            p256dh,
            auth,
            vapid_key,
            encoding,
            ..
        } = address_of(device)?
        else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        let path = path_of(endpoint).ok_or(Reason::AddressInvalid)?;
        let mut keys = access.of_vapid_keys.iter();
        let authorization = keys.find(|(key, _)| *key == **vapid_key);
        let (_, authorization) = authorization.ok_or(Reason::VapidKeyMissing)?;
        let (mut headers, body) = self.shared(prepared, now);
        let body = personal.write(&body, prepared.insert_at, false);
        let body = match encoding {
            WebPushEncoding::Aes128gcm => encrypt(&body, &DeviceKeys { p256dh, auth })?,
            WebPushEncoding::Aesgcm => {
                let encrypted = encrypt_aesgcm(&body, &DeviceKeys { p256dh, auth })?;
                headers.insert(CONTENT_ENCODING, HeaderValue::from_static("aesgcm"));
                let salt = BASE64_URL_SAFE_NO_PAD.encode(encrypted.salt);
                let dh = BASE64_URL_SAFE_NO_PAD.encode(encrypted.public_key);
                headers.insert(ENCRYPTION, unshared(header(&format!("salt={salt}"))));
                headers.insert(CRYPTO_KEY, unshared(header(&format!("dh={dh}"))));
                encrypted.body
            }
        };
        // WNS refuses a body without it.
        headers.insert(CONTENT_LENGTH, body.len().into());
        headers.insert(AUTHORIZATION, authorization.clone());
        Ok(PushRequest {
            path,
            headers,
            body: body.into(),
        })
    }

    fn outcome(
        &self,
        answer: &Answer,
        device: &Device,
        last_accepted: Option<Millis>,
        now: Millis,
    ) -> Outcome {
        let service = match &device.address {
            Some(Address::WebPush { origin, .. }) => Service::of(&origin.0),
            _ => Service::Other,
        };
        let later = |first, reason, scope, words| {
            let wait = Backoff::doubling(Duration::from_secs(first)).as_asked(answer, now);
            Outcome::later(wait, reason, scope, words)
        };
        if answer.status.is_success() {
            return match service.loss_of(answer) {
                Some("dropped") => Outcome::failed(Reason::DroppedByProvider, "dropped".into()),
                Some(word) => later(60, Reason::DeviceThrottled, Scope::Device, word.into()),
                None => Outcome::Accepted { provider_id: None },
            };
        }
        let (word, problem) = service.read(answer);
        let problem = problem.unwrap_or_else(|| service.problem_of(answer.status.as_u16()));
        let words = words_of(word, answer);
        let is_trusted = service != Service::Other
            || last_accepted.is_some_and(|at| now - at <= millis(TRUST_TIME));
        match problem {
            Problem::Gone => Outcome::gone(words),
            Problem::NotFound if is_trusted => Outcome::gone(words),
            // A broken proxy of a small push server must not remove all its devices.
            Problem::NotFound => Outcome::invalid(Reason::EndpointNotFound, words),
            Problem::Credentials => Outcome::invalid(Reason::CredentialsRefused, words),
            Problem::Blocked => Outcome::refused(Reason::DomainBlocked, words),
            Problem::Request => Outcome::failed(Reason::RequestRefused, words),
            Problem::TooLarge => Outcome::failed(Reason::PayloadTooLarge, words),
            Problem::Redirected => Outcome::failed(Reason::EndpointRedirected, words),
            Problem::Unexpected => Outcome::failed(Reason::UnexpectedAnswer, words),
            Problem::DeviceThrottled => later(60, Reason::DeviceThrottled, Scope::Device, words),
            Problem::Throttled => later(60, Reason::ProviderThrottled, Scope::Target, words),
            Problem::Unavailable => Outcome::unavailable(answer, words, now),
            Problem::Closed => Outcome::Again {
                reason: Reason::ConnectionClosed,
            },
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        match address_of(device)? {
            Address::WebPush { vapid_key, .. } if !self.vapid_keys.contains(vapid_key) => {
                Err(Reason::VapidKeyMissing.into())
            }
            Address::WebPush { origin, .. } if origin.authority().is_none() => {
                Err(Reason::AddressInvalid.into())
            }
            Address::WebPush { origin, .. } => Ok(TargetKey {
                app: self.app.clone(),
                provider: ProviderKind::WebPush,
                scope: origin.0.clone(),
            }),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, key: &TargetKey) -> Target {
        let authority = Origin(key.scope.clone()).authority();
        let is_known_server = self.known_servers.contains(&*key.scope);
        Target {
            key: key.clone(),
            authority: authority.expect("`target` refuses the others"),
            alpn: Alpn::H2OrHttp1,
            is_from_device: true,
            is_known_server,
            limits: ConnectionLimits {
                max_connections: if is_known_server {
                    MAX_KNOWN_CONNECTIONS
                } else {
                    MAX_CONNECTIONS
                },
                starts_with_one: false,
            },
        }
    }
}

/// Path and query of an endpoint, encoded like the origin of the device.
fn path_of(endpoint: &str) -> Option<PathAndQuery> {
    let url: Uri = Url::parse(endpoint).ok()?.as_str().parse().ok()?;
    url.into_parts().path_and_query
}

/// Whether this is the origin of one of the push services of the large browsers. They have no other
/// port, and only a stranger would name one, where nobody may answer.
pub fn is_known_service(origin: &str) -> bool {
    Service::of(origin) != Service::Other && !host_of(origin).contains(':')
}

/// Whether this is a push service whose host is always the same. The others have names below their
/// domain, and a device can invent any number of those.
pub fn has_fixed_host(origin: &str) -> bool {
    [
        "fcm.googleapis.com",
        "jmt17.google.com",
        "updates.push.services.mozilla.com",
        "web.push.apple.com",
    ]
    .contains(&host_of(origin))
}

fn host_of(origin: &str) -> &str {
    origin.trim_start_matches("https://")
}

/// Who runs a push server. The host decides it, and not the platform of the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Service {
    Google,
    Mozilla,
    Apple,
    Windows,
    Other,
}

/// What an answer says, before anything else is considered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Problem {
    Gone,
    NotFound,
    Credentials,
    Blocked,
    /// A mistake of ours.
    Request,
    TooLarge,
    Redirected,
    Unexpected,
    DeviceThrottled,
    Throttled,
    Unavailable,
    /// The connection was closed before the request.
    Closed,
}

/// <https://developer.apple.com/documentation/usernotifications/sending-web-push-notifications-in-web-apps-and-browsers>
/// lists the reasons without a status, so a known one decides alone.
const APPLE_REASONS: &[(&str, Problem)] = &[
    ("BadAuthorizationHeader", Problem::Request),
    ("BadJwtToken", Problem::Credentials),
    ("BadPath", Problem::Gone),
    ("BadTtl", Problem::Request),
    ("BadUrgency", Problem::Request),
    ("BadVapidPublicKey", Problem::Credentials),
    ("BadWebPushRequest", Problem::Request),
    ("BadWebPushTopic", Problem::Request),
    ("IdleTimeout", Problem::Closed),
    ("InternalServerError", Problem::Unavailable),
    ("MethodNotAllowed", Problem::Request),
    ("PayloadTooLarge", Problem::TooLarge),
    ("ServiceUnavailable", Problem::Unavailable),
    ("Shutdown", Problem::Unavailable),
    ("TooManyRequests", Problem::DeviceThrottled),
    ("VapidPkHashMismatch", Problem::Credentials),
];

/// The meaning of `errno`, from <https://mozilla-services.github.io/autopush-rs/errors.html>. It is
/// not always there, so the status decides where it is enough.
const MOZILLA_ERRORS: &[(u16, &str, Option<Problem>)] = &[
    (101, "Missing necessary crypto keys", Some(Problem::Request)),
    (102, "Invalid URL endpoint", None),
    (103, "Expired URL endpoint", None),
    (104, "Data payload too large", None),
    (105, "Endpoint became unavailable during request", None),
    (106, "Invalid subscription", None),
    (108, "Router type is invalid", Some(Problem::Request)),
    (109, "Invalid authentication", None),
    (110, "Invalid crypto keys specified", Some(Problem::Request)),
    (111, "Missing Required Header", Some(Problem::Request)),
    (112, "Invalid TTL header value", Some(Problem::Request)),
    (113, "Invalid Topic header value", Some(Problem::Request)),
];

impl Service {
    fn of(origin: &str) -> Self {
        let host = host_of(origin);
        let host = host.split_once(':').map_or(host, |(name, _)| name);
        match host {
            "fcm.googleapis.com" | "jmt17.google.com" => Self::Google,
            _ if host.ends_with(".push.services.mozilla.com") => Self::Mozilla,
            _ if host.ends_with(".push.apple.com") => Self::Apple,
            "notify.windows.com" => Self::Windows,
            _ if host.ends_with(".notify.windows.com") => Self::Windows,
            _ => Self::Other,
        }
    }

    /// The word of an answer that takes a message and says that it does not go to the device. See
    /// <https://learn.microsoft.com/en-us/windows/apps/develop/notifications/push-notifications/push-request-response-headers>.
    fn loss_of(self, answer: &Answer) -> Option<&'static str> {
        let status = answer.headers.get("x-wns-status");
        let status = status.filter(|_| self == Self::Windows)?.as_bytes();
        let mut words = ["dropped", "channelthrottled"].into_iter();
        words.find(|word| status.trim_ascii().eq_ignore_ascii_case(word.as_bytes()))
    }

    /// The word of the documentation, and what it means when the status is not enough.
    fn read(self, answer: &Answer) -> (Option<&'static str>, Option<Problem>) {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct ErrorBody {
            /// Of Apple.
            reason: Box<str>,
            /// Of Mozilla.
            errno: Option<u16>,
        }

        let error = || serde_json::from_slice::<ErrorBody>(&answer.body).unwrap_or_default();
        match self {
            Self::Apple => {
                let reason = error().reason;
                let mut known = APPLE_REASONS.iter().copied();
                known.find(|(word, _)| *word == &*reason).unzip()
            }
            Self::Mozilla => {
                let errno = error().errno;
                let mut known = MOZILLA_ERRORS.iter();
                let known = known.find(|(number, ..)| Some(*number) == errno);
                known.map_or((None, None), |(_, word, problem)| (Some(word), *problem))
            }
            Self::Windows => {
                let description = answer.headers.get("x-wns-error-description");
                let description = description.and_then(|text| text.to_str().ok());
                let is_blocked = answer.status == 410
                    && description.is_some_and(|text| text.contains("Domain Blocked"));
                is_blocked
                    .then_some(("Domain Blocked", Problem::Blocked))
                    .unzip()
            }
            Self::Google | Self::Other => (None, None),
        }
    }

    fn problem_of(self, status: u16) -> Problem {
        match status {
            300..400 => Problem::Redirected,
            400 | 401 | 403 => Problem::Credentials,
            404 => Problem::NotFound,
            406 if self == Self::Windows => Problem::Throttled,
            410 => Problem::Gone,
            413 => Problem::TooLarge,
            429 if self == Self::Apple => Problem::DeviceThrottled,
            429 => Problem::Throttled,
            500.. => Problem::Unavailable,
            _ => Problem::Unexpected,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use serde_json::json;

    use super::*;
    use crate::{
        crypto::{
            encryption::testing::{decrypt, device_key},
            jwt::EcKey,
        },
        model::Platform,
        providers::testing::{
            CREATED_AT, about, access, answer, assert_hides, assert_previewed, content, head_of,
        },
        testing::{self, APP, WEB_PUSH_KEYS},
    };

    fn web() -> Variant {
        Variant::plain(Platform::Web)
    }

    fn provider() -> &'static WebPush {
        static PROVIDER: LazyLock<WebPush> = LazyLock::new(|| {
            let app = App::for_tests(APP);
            WebPush::new(&app, app.web_push.as_ref().unwrap())
        });
        &PROVIDER
    }

    fn browser(endpoint: &str) -> Device {
        testing::device("ann", "laptop", testing::web_push(endpoint))
    }

    fn declaration(content: &Content, about: &About<'_>) -> String {
        let prepared = provider().prepare(content, about, web()).unwrap();
        assert_eq!(prepared.size, prepared.body.len());
        String::from_utf8(prepared.body.into()).unwrap()
    }

    /// The headers are of <https://www.rfc-editor.org/rfc/rfc8030#section-5> and
    /// <https://www.rfc-editor.org/rfc/rfc8291#section-5>.
    #[test]
    fn makes_a_request() {
        let device = browser("https://push.example.net/push/JzLQ3raZJfFBR0aqvOMsLrt54w4rJUsV?a=b");
        let content = content(json!({ "title": "Hello" }));
        let prepared = provider().prepare(&content, &about(), web()).unwrap();
        let now = CREATED_AT + 1500;
        let request = provider()
            .request(&prepared, &Personal::default(), &device, &access(), now)
            .unwrap();
        let length = format!("content-length: {}", prepared.size + 103);
        assert_eq!(
            head_of(&request),
            [
                "POST /push/JzLQ3raZJfFBR0aqvOMsLrt54w4rJUsV?a=b",
                "authorization: vapid fake",
                "content-encoding: aes128gcm",
                &length,
                "content-type: application/octet-stream",
                "topic: CWMFe_vx6q76TlnHhaequQ",
                "ttl: 3598",
                "urgency: high",
            ]
        );
        assert_eq!(request.body.len(), prepared.size + 103);
        let auth = crate::message::decode_key(Some(WEB_PUSH_KEYS.1)).unwrap();
        let body = decrypt(&request.body, &device_key(), &auth);
        assert_eq!(body, prepared.body);
        assert_previewed(provider(), &prepared, now, &request, &body);
    }

    /// <https://www.w3.org/TR/push-api/#declarative-push-message>
    #[test]
    fn declares_a_notification() {
        let content = content(json!({
            "title": "Your \"order\"",
            "subtitle": "Number 1042",
            "text": "It is on its way.",
            "data": { "order": "1042", "name": "\u{fc}" },
            "link": "https://shop.example/orders/1042",
        }));
        let expected = concat!(
            r#"{"web_push":8030,"notification":{"title":"Your \"order\"","#,
            r#""body":"Number 1042\nIt is on its way.","#,
            r#""navigate":"https://shop.example/orders/1042","tag":"CWMFe_vx6q76TlnHhaequQ","#,
            r#""data":{"sous_push":{"id":"msg_01a2ce8bd40070008000000000000001"},"#,
            r#""name":"ü","order":"1042"}},"mutable":true}"#,
        );
        assert_eq!(declaration(&content, &about()), expected);
    }

    #[test]
    fn maps_rich_fields_omits_sound_and_badge_and_rejects_silent() {
        use crate::message::{Action, Extras};

        let mut content = content(json!({
            "title": "Order ready",
            "text": "Pick it up.",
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
                    id: "later".into(),
                    title: "Later".into(),
                    link: None,
                },
            ],
            sound: Some("chime.caf".into()),
            badge: Some(4),
            ..Extras::default()
        }));
        let body: serde_json::Value =
            serde_json::from_str(&declaration(&content, &about())).unwrap();
        assert_eq!(
            body,
            json!({
                "web_push": 8030,
                "notification": {
                    "title": "Order ready",
                    "body": "Pick it up.",
                    "navigate": "https://shop.example/orders/7",
                    "tag": "CWMFe_vx6q76TlnHhaequQ",
                    "image": "https://cdn.shop.example/order.png",
                    "actions": [
                        { "action": "open", "title": "Open", "navigate": "https://shop.example/orders/7/open" },
                        { "action": "later", "title": "Later", "navigate": "https://shop.example/orders/7" }
                    ],
                    "data": {
                        "sous_push": { "id": "msg_01a2ce8bd40070008000000000000001" }
                    }
                }
            })
        );
        // Sound and numeric badge are omitted because browsers do not support them.
        assert!(body["notification"].get("sound").is_none());
        assert!(body["notification"].get("badge").is_none());

        // Silent messages are not supported on Web Push.
        let silent = Content {
            extras: Some(Box::new(Extras {
                is_silent: true,
                ..Extras::default()
            })),
            ..Content::default()
        };
        let refusal = provider().prepare(&silent, &about(), web()).err().unwrap();
        assert_eq!(refusal.reason, Reason::NotSupported);
        assert_eq!(refusal.size, None);
    }

    #[test]
    fn a_notification_always_has_a_title() {
        let start = |content| {
            let text = declaration(&content, &about());
            let (start, _) = text.split_once(r#","navigate""#).unwrap();
            start.to_owned()
        };
        assert_eq!(
            start(content(json!({ "text": "Hello" }))),
            r#"{"web_push":8030,"notification":{"title":"Hello""#
        );
        assert_eq!(
            start(content(
                json!({ "title": "", "subtitle": "Hello", "text": "Ann" })
            )),
            r#"{"web_push":8030,"notification":{"title":"Hello","body":"Ann""#
        );
    }

    #[test]
    fn opens_the_link_of_the_app_without_another_one() {
        let app = App::for_tests(APP);
        let config = app.web_push.as_ref().unwrap();
        let link = |link: Option<&str>| {
            let config = WebPushConfig {
                default_link: link.map(Into::into),
                ..config.clone()
            };
            let content = content(json!({ "title": "Hello" }));
            let prepared = WebPush::new(&app, &config).prepare(&content, &about(), web());
            let body: serde_json::Value = serde_json::from_slice(&prepared.unwrap().body).unwrap();
            assert_eq!(body.get("mutable"), None, "there is no data");
            body["notification"].get("navigate").cloned()
        };
        let default = "https://shop.example/inbox";
        assert_eq!(link(Some(default)), Some(default.into()));
        assert_eq!(link(None), None);
    }

    #[test]
    fn says_how_urgent_a_message_is_and_how_long_it_lives() {
        for (urgency, expires_at, expected) in [
            (Urgency::Low, CREATED_AT, ["ttl: 0", "urgency: low"]),
            (
                Urgency::Normal,
                CREATED_AT - 1,
                ["ttl: 0", "urgency: normal"],
            ),
            (
                Urgency::Urgent,
                Millis::MAX,
                ["ttl: 2419200", "urgency: high"],
            ),
        ] {
            let about = About {
                urgency,
                expires_at,
                ..about()
            };
            let content = content(json!({ "title": "Hello" }));
            let prepared = provider().prepare(&content, &about, web()).unwrap();
            let device = browser("https://push.example.net/a");
            let request = provider().request(
                &prepared,
                &Personal::default(),
                &device,
                &access(),
                CREATED_AT,
            );
            let head = head_of(&request.unwrap());
            assert_eq!(head[head.len() - 2..], expected);
        }
    }

    #[test]
    fn a_request_has_at_most_4096_bytes() {
        let prepare = |length| {
            let content = content(json!({ "title": "x".repeat(length) }));
            provider().prepare(&content, &about(), web())
        };
        let largest = 3993 - prepare(0).unwrap().size;
        let prepared = prepare(largest).unwrap();
        assert_eq!(prepared.size, 3993);
        let device = browser("https://push.example.net/a");
        let request = provider().request(
            &prepared,
            &Personal::default(),
            &device,
            &access(),
            CREATED_AT,
        );
        assert_eq!(request.unwrap().body.len(), 4096);
        let refusal = prepare(largest + 1).err().unwrap();
        assert_eq!(refusal.reason, Reason::PayloadTooLarge);
        assert_eq!(refusal.size, Some((3994, 3993)));
    }

    #[test]
    fn each_origin_is_a_target() {
        for (endpoint, scope, authority) in [
            (
                "https://Push.example/a?b",
                "https://push.example",
                "push.example",
            ),
            (
                "https://push.example:443/a",
                "https://push.example",
                "push.example",
            ),
            (
                "https://push.example:8443",
                "https://push.example:8443",
                "push.example:8443",
            ),
            (
                "https://[2001:db8::1]/a",
                "https://[2001:db8::1]",
                "[2001:db8::1]",
            ),
        ] {
            let key = provider().target(&browser(endpoint)).unwrap();
            assert_eq!((&*key.app, &*key.scope), (APP, scope));
            let target = provider().connection_to(&key);
            assert_eq!((target.key, target.authority.as_str()), (key, authority));
            assert_eq!(target.alpn, Alpn::H2OrHttp1);
            assert!(target.is_from_device && !target.limits.starts_with_one);
        }
        let other = testing::device("ann", "phone", testing::fcm("a"));
        let refusal = provider().target(&other).unwrap_err();
        assert_eq!(refusal, Reason::ProviderNotConfigured.into());
    }

    #[test]
    fn a_path_is_encoded_like_a_browser_does_it() {
        for (endpoint, expected) in [
            ("https://push.example", "/"),
            ("https://push.example?up=1", "/?up=1"),
            ("https://push.example/\u{fc} a", "/%C3%BC%20a"),
        ] {
            assert_eq!(path_of(endpoint).unwrap(), expected);
        }
    }

    const GOOGLE: &str = "https://fcm.googleapis.com/fcm/send/a";
    const MOZILLA: &str = "https://updates.push.services.mozilla.com/wpush/v2/a";
    const APPLE: &str = "https://web.push.apple.com/a";
    const WINDOWS: &str = "https://db5p.notify.windows.com/w/?token=a";
    const OTHER: &str = "https://push.example/a";
    const ALL: [&str; 5] = [GOOGLE, MOZILLA, APPLE, WINDOWS, OTHER];

    fn outcome(endpoint: &str, answer: &Answer) -> Outcome {
        provider().outcome(answer, &browser(endpoint), None, CREATED_AT)
    }

    fn later(seconds: u64, reason: Reason, scope: Scope, words: &str) -> Outcome {
        let wait = Backoff::doubling(Duration::from_secs(seconds));
        Outcome::later(wait, reason, scope, words.to_owned().into())
    }

    #[test]
    fn every_success_is_accepted() {
        let accepted = Outcome::Accepted { provider_id: None };
        for endpoint in ALL {
            for status in [200, 201, 202, 204] {
                assert_eq!(outcome(endpoint, &answer(status, &[], "")), accepted);
            }
        }
    }

    /// <https://learn.microsoft.com/en-us/windows/apps/develop/notifications/push-notifications/push-request-response-headers>
    #[test]
    fn knows_the_answers_of_windows() {
        let status = |status| answer(200, &[("x-wns-status", status)], "");
        let accepted = Outcome::Accepted { provider_id: None };
        let dropped = Outcome::failed(Reason::DroppedByProvider, "dropped".into());
        let throttled = later(
            60,
            Reason::DeviceThrottled,
            Scope::Device,
            "channelthrottled",
        );
        for (word, expected) in [
            ("received", &accepted),
            ("dropped", &dropped),
            ("Dropped", &dropped),
            ("channelthrottled", &throttled),
            ("channelThrottled ", &throttled),
        ] {
            assert_eq!(outcome(WINDOWS, &status(word)), *expected, "{word}");
            assert_eq!(outcome(OTHER, &status(word)), accepted);
        }

        let description = "The channel is gone: Domain Blocked by abuse policy";
        let blocked = answer(410, &[("x-wns-error-description", description)], "");
        let refused = Outcome::refused(Reason::DomainBlocked, "Domain Blocked".into());
        let gone = Outcome::gone("status 410".into());
        assert_eq!(outcome(WINDOWS, &blocked), refused);
        assert_eq!(outcome(OTHER, &blocked), gone);
        assert_eq!(outcome(WINDOWS, &answer(410, &[], "")), gone);

        let throttled = later(60, Reason::ProviderThrottled, Scope::Target, "status 406");
        assert_eq!(outcome(WINDOWS, &answer(406, &[], "")), throttled);
        let unexpected = Outcome::failed(Reason::UnexpectedAnswer, "status 406".into());
        assert_eq!(outcome(OTHER, &answer(406, &[], "")), unexpected);
    }

    #[test]
    fn knows_what_a_status_means() {
        for endpoint in ALL {
            for status in [
                301, 302, 307, 308, 400, 401, 403, 410, 413, 418, 429, 500, 503, 507,
            ] {
                let words = format!("status {status}");
                let throttled_scope = match endpoint {
                    APPLE => (Reason::DeviceThrottled, Scope::Device),
                    _ => (Reason::ProviderThrottled, Scope::Target),
                };
                let expected = match status {
                    301..=308 => Outcome::failed(Reason::EndpointRedirected, words.into()),
                    400..=403 => Outcome::invalid(Reason::CredentialsRefused, words.into()),
                    410 => Outcome::gone(words.into()),
                    413 => Outcome::failed(Reason::PayloadTooLarge, words.into()),
                    418 => Outcome::failed(Reason::UnexpectedAnswer, words.into()),
                    429 => later(60, throttled_scope.0, throttled_scope.1, &words),
                    _ => later(10, Reason::ProviderUnavailable, Scope::Delivery, &words),
                };
                for body in ["", "<html>", r#"{"errno":null}"#, r#"{"reason":"New"}"#] {
                    let outcome = outcome(endpoint, &answer(status, &[], body));
                    assert_eq!(outcome, expected, "{endpoint} {status} {body}");
                }
            }
        }
    }

    #[test]
    fn a_browser_gets_nothing_signed_with_another_key() {
        let mut other = browser(OTHER);
        let Some(Address::WebPush { vapid_key, .. }) = &mut other.address else {
            panic!("it is a browser");
        };
        **vapid_key = EcKey::generate().public_key();
        let refusal = Refusal::from(Reason::VapidKeyMissing);
        assert_eq!(provider().target(&other), Err(refusal.clone()));
        assert!(provider().target(&browser(OTHER)).is_ok());
        let content = content(json!({ "title": "Hello" }));
        let prepared = provider().prepare(&content, &about(), web()).unwrap();
        let request = provider().request(
            &prepared,
            &Personal::default(),
            &other,
            &access(),
            CREATED_AT,
        );
        assert_eq!(request.unwrap_err(), refusal);
    }

    /// Registration refuses it, but a row that another version stored can have it.
    #[test]
    fn refuses_a_browser_at_a_host_that_cannot_be_used() {
        for endpoint in [
            "https://push{1}.example/x",
            "https://push%7B1%7D.example/x",
            "http://push.example/x",
        ] {
            let target = provider().target(&browser(endpoint));
            assert_eq!(target, Err(Reason::AddressInvalid.into()), "{endpoint}");
        }
    }

    #[test]
    fn a_small_push_server_must_work_to_remove_a_device() {
        let not_found = answer(404, &[], "");
        let gone = Outcome::gone("status 404".into());
        let kept = Outcome::invalid(Reason::EndpointNotFound, "status 404".into());
        for endpoint in [GOOGLE, MOZILLA, APPLE, WINDOWS] {
            assert_eq!(outcome(endpoint, &not_found), gone, "{endpoint}");
        }
        let minutes_ago = |minutes: Option<Millis>| {
            let last_accepted = minutes.map(|minutes| CREATED_AT - minutes * 60_000);
            provider().outcome(&not_found, &browser(OTHER), last_accepted, CREATED_AT)
        };
        assert_eq!(minutes_ago(None), kept);
        assert_eq!(minutes_ago(Some(11)), kept);
        assert_eq!(minutes_ago(Some(10)), gone);
        // Another host cannot claim to be a known service.
        for endpoint in [
            "https://fcm.googleapis.com.example/a",
            "https://notify.windows.com.example/a",
            "https://evilpush.apple.com/a",
        ] {
            assert_eq!(outcome(endpoint, &not_found), kept, "{endpoint}");
        }
        let with_port = "https://fcm.googleapis.com:8443";
        assert_eq!(outcome(&format!("{with_port}/a"), &not_found), gone);
        assert!(!is_known_service(with_port));
        assert!(is_known_service("https://fcm.googleapis.com"));
        for (endpoint, is_fixed) in [
            (GOOGLE, true),
            (MOZILLA, true),
            (APPLE, true),
            (WINDOWS, false),
            ("https://other.push.apple.com/a", false),
            ("https://web.push.apple.com:8443/a", false),
        ] {
            let origin = Origin::of(endpoint).unwrap();
            assert_eq!(has_fixed_host(&origin.0), is_fixed, "{endpoint}");
        }
    }

    #[test]
    fn a_reason_of_apple_decides_alone() {
        let failed = |reason| move |word| Outcome::failed(reason, word);
        let invalid = |word| Outcome::invalid(Reason::CredentialsRefused, word);
        let gone = Outcome::gone;
        type Row<'a> = (&'static str, &'a dyn Fn(crate::story::Words) -> Outcome);
        let rows: &[Row] = &[
            ("BadAuthorizationHeader", &failed(Reason::RequestRefused)),
            ("BadJwtToken", &invalid),
            ("BadPath", &gone),
            ("BadTtl", &failed(Reason::RequestRefused)),
            ("BadUrgency", &failed(Reason::RequestRefused)),
            ("BadVapidPublicKey", &invalid),
            ("BadWebPushRequest", &failed(Reason::RequestRefused)),
            ("BadWebPushTopic", &failed(Reason::RequestRefused)),
            ("IdleTimeout", &|_| Outcome::Again {
                reason: Reason::ConnectionClosed,
            }),
            ("InternalServerError", &|word| {
                later(10, Reason::ProviderUnavailable, Scope::Delivery, &word)
            }),
            ("MethodNotAllowed", &failed(Reason::RequestRefused)),
            ("PayloadTooLarge", &failed(Reason::PayloadTooLarge)),
            ("ServiceUnavailable", &|word| {
                later(10, Reason::ProviderUnavailable, Scope::Delivery, &word)
            }),
            ("Shutdown", &|word| {
                later(10, Reason::ProviderUnavailable, Scope::Delivery, &word)
            }),
            ("TooManyRequests", &|word| {
                later(60, Reason::DeviceThrottled, Scope::Device, &word)
            }),
            ("VapidPkHashMismatch", &invalid),
        ];
        for (reason, expected) in rows {
            let body = json!({ "reason": reason }).to_string();
            for status in [400, 403, 503] {
                let outcome = outcome(APPLE, &answer(status, &[], &*body));
                assert_eq!(outcome, expected((*reason).into()), "{status} {reason}");
            }
        }
        let tested: Vec<_> = rows.iter().map(|(reason, _)| *reason).collect();
        let known: Vec<_> = APPLE_REASONS.iter().map(|(reason, _)| *reason).collect();
        assert_eq!(tested, known);
    }

    /// <https://mozilla-services.github.io/autopush-rs/errors.html>
    #[test]
    fn a_number_of_mozilla_says_whose_mistake_it_is() {
        let failed = Outcome::failed;
        let gone = |_, words| Outcome::gone(words);
        type Row = (
            u16,
            u16,
            fn(Reason, crate::story::Words) -> Outcome,
            Reason,
            &'static str,
        );
        let rows: &[Row] = &[
            (
                400,
                101,
                failed,
                Reason::RequestRefused,
                "Missing necessary crypto keys",
            ),
            (404, 102, gone, Reason::DeviceGone, "Invalid URL endpoint"),
            (410, 103, gone, Reason::DeviceGone, "Expired URL endpoint"),
            (
                413,
                104,
                failed,
                Reason::PayloadTooLarge,
                "Data payload too large",
            ),
            (
                410,
                105,
                gone,
                Reason::DeviceGone,
                "Endpoint became unavailable during request",
            ),
            (410, 106, gone, Reason::DeviceGone, "Invalid subscription"),
            (
                400,
                108,
                failed,
                Reason::RequestRefused,
                "Router type is invalid",
            ),
            (
                401,
                109,
                Outcome::invalid,
                Reason::CredentialsRefused,
                "Invalid authentication",
            ),
            (
                400,
                110,
                failed,
                Reason::RequestRefused,
                "Invalid crypto keys specified",
            ),
            (
                400,
                111,
                failed,
                Reason::RequestRefused,
                "Missing Required Header",
            ),
            (
                400,
                112,
                failed,
                Reason::RequestRefused,
                "Invalid TTL header value",
            ),
            (
                400,
                113,
                failed,
                Reason::RequestRefused,
                "Invalid Topic header value",
            ),
        ];
        for (status, errno, expected, reason, word) in rows {
            let body = json!({ "code": status, "errno": errno, "message": "x" }).to_string();
            let outcome = outcome(MOZILLA, &answer(*status, &[], body));
            assert_eq!(outcome, expected(*reason, (*word).into()), "{errno}");
        }
        assert_eq!(rows.len(), MOZILLA_ERRORS.len());
    }

    #[test]
    fn waits_as_long_as_the_service_asks() {
        for (endpoint, status, scope) in [
            (MOZILLA, 429, Scope::Target),
            (WINDOWS, 406, Scope::Target),
            (OTHER, 503, Scope::Target),
        ] {
            let outcome = outcome(endpoint, &answer(status, &[("retry-after", "120")], ""));
            assert!(
                matches!(outcome, Outcome::Later { wait, scope: actual, .. }
                    if (wait.at_least, actual) == (Some(Duration::from_secs(120)), scope)),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn an_outcome_has_no_free_text() {
        let bodies = [
            "hunter2".to_owned(),
            json!({ "reason": "hunter2" }).to_string(),
            json!({ "errno": 103, "error": "hunter2", "message": "hunter2" }).to_string(),
        ];
        for endpoint in ALL {
            assert_hides(provider(), &browser(endpoint), "hunter2", &bodies);
        }
    }

    #[test]
    fn renders_grouped_notification_in_web_push_title() {
        let mut app = App::for_tests(testing::APP);
        app.grouping = Some(crate::config::GroupingConfig {
            window: Duration::from_secs(30),
            text: std::collections::BTreeMap::from([
                ("en".into(), "{{ count }} new messages".into()),
                ("de".into(), "{{ count }} neue Nachrichten".into()),
            ]),
        });
        let wp = WebPush::new(&app, app.web_push.as_ref().unwrap());
        let content = Content {
            title: Some("Original".into()),
            text: Some("Single message".into()),
            ..Content::default()
        };
        let variant = Variant {
            platform: Platform::Web,
            language: Some("de".into()),
            grouped: Some(7),
            is_sealed: false,
        };
        let prepared = wp.prepare(&content, &about(), variant).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&prepared.body).unwrap();
        assert_eq!(body["notification"]["title"], "7 neue Nachrichten");
        assert!(body["notification"]["body"].is_null());
        assert_eq!(body["notification"]["tag"], about().replace_id.text());
        assert_eq!(
            prepared.headers["topic"],
            about().replace_id.text().as_str()
        );
    }

    #[test]
    fn makes_an_aesgcm_request_for_kaios_2_5() {
        use crate::crypto::encryption::{AESGCM_OVERHEAD, testing::decrypt_aesgcm};

        let mut device = browser("https://push.kaiostech.com:8443/wpush/v2/abc");
        device.platform = Platform::Kaios;
        if let Some(Address::WebPush { encoding, .. }) = &mut device.address {
            *encoding = WebPushEncoding::Aesgcm;
        }
        let content = content(json!({ "title": "Hello KaiOS" }));
        let prepared = provider()
            .prepare(&content, &about(), Variant::plain(Platform::Kaios))
            .unwrap();
        let now = CREATED_AT + 1500;
        let request = provider()
            .request(&prepared, &Personal::default(), &device, &access(), now)
            .unwrap();
        assert_eq!(request.headers[CONTENT_ENCODING], "aesgcm");
        assert_eq!(request.headers[AUTHORIZATION], "vapid fake");
        assert_eq!(request.body.len(), prepared.size + AESGCM_OVERHEAD);
        assert_eq!(
            request.headers[CONTENT_LENGTH],
            request.body.len().to_string().as_str()
        );
        let salt_hdr = request.headers[ENCRYPTION].to_str().unwrap();
        let dh_hdr = request.headers[CRYPTO_KEY].to_str().unwrap();
        assert!(request.headers[ENCRYPTION].is_sensitive());
        assert!(request.headers[CRYPTO_KEY].is_sensitive());
        let salt: [u8; 16] = crate::message::decode_key(salt_hdr.strip_prefix("salt=")).unwrap();
        let dh: [u8; 65] = crate::message::decode_key(dh_hdr.strip_prefix("dh=")).unwrap();
        let auth = crate::message::decode_key(Some(WEB_PUSH_KEYS.1)).unwrap();
        let body = decrypt_aesgcm(&request.body, &salt, &dh, &device_key(), &auth);
        assert_eq!(body, prepared.body);
    }

    #[test]
    fn retries_507_with_backoff_and_retry_after_without_removing_device() {
        let plain = outcome(OTHER, &answer(507, &[], ""));
        assert_eq!(
            plain,
            later(
                10,
                Reason::ProviderUnavailable,
                Scope::Delivery,
                "status 507"
            )
        );
        let with_retry = outcome(OTHER, &answer(507, &[("retry-after", "45")], ""));
        assert!(matches!(
            with_retry,
            Outcome::Later {
                wait,
                reason: Reason::ProviderUnavailable,
                scope: Scope::Target,
                ..
            } if wait.at_least == Some(Duration::from_secs(45))
        ));
    }

    #[test]
    fn known_servers_are_not_strangers_but_still_check_addresses() {
        let mut app = App::for_tests(testing::APP);
        app.unified_push = Some(crate::config::UnifiedPushConfig {
            confirm: false,
            known_servers: BTreeSet::from(["https://ntfy.example.org".into()]),
        });
        let wp = WebPush::new(&app, app.web_push.as_ref().unwrap());
        let known_key = wp
            .target(&browser("https://ntfy.example.org/up123"))
            .unwrap();
        let known_target = wp.connection_to(&known_key);
        assert!(known_target.is_from_device);
        assert!(known_target.is_known_server);
        assert!(!known_target.is_stranger());
        assert!(!known_target.is_one_of_many());
        assert_eq!(known_target.limits.max_connections, MAX_KNOWN_CONNECTIONS);

        let stranger_key = wp
            .target(&browser("https://unknown.example/up123"))
            .unwrap();
        let stranger_target = wp.connection_to(&stranger_key);
        assert!(stranger_target.is_from_device);
        assert!(!stranger_target.is_known_server);
        assert!(stranger_target.is_stranger());
        assert!(stranger_target.is_one_of_many());
        assert_eq!(stranger_target.limits.max_connections, MAX_CONNECTIONS);
    }

    #[test]
    fn confirmation_message_includes_confirm_code_and_is_mutable() {
        use crate::message::Extras;

        let content = Content {
            title: Some("Confirm push endpoint".into()),
            extras: Some(Box::new(Extras {
                confirm: Some("confirm-code-sample".into()),
                ..Extras::default()
            })),
            ..Content::default()
        };
        let body: serde_json::Value =
            serde_json::from_str(&declaration(&content, &about())).unwrap();
        assert_eq!(body["mutable"], true);
        assert_eq!(
            body["notification"]["data"]["sous_push"]["confirm"],
            "confirm-code-sample"
        );
    }

    #[test]
    fn passes_backend_sealed_payload_through_with_neutral_title_and_outer_web_push_encryption() {
        use crate::{
            config::EncryptionConfig,
            crypto::encryption::testing::{decrypt, device_key},
            message::{Extras, decode_key},
        };

        let mut app = App::for_tests(testing::APP);
        app.encryption = Some(EncryptionConfig {
            neutral_text: std::collections::BTreeMap::from([(
                "en".into(),
                "Encrypted web alert".into(),
            )]),
            required: true,
        });
        let wp = WebPush::new(&app, app.web_push.as_ref().unwrap());
        let msg = Content {
            extras: Some(Box::new(Extras {
                sealed: std::collections::BTreeMap::from([(
                    "phone".into(),
                    "opaque-backend-blob".into(),
                )]),
                ..Extras::default()
            })),
            ..Content::default()
        };
        let prepared = wp
            .prepare(
                &msg,
                &about(),
                Variant {
                    platform: Platform::Web,
                    language: None,
                    grouped: None,
                    is_sealed: true,
                },
            )
            .unwrap();
        let personal = Personal {
            sealed: Some("opaque-backend-blob"),
            ..Personal::default()
        };
        let dev = browser("https://updates.push.services.mozilla.com/wpush/v2/sub1");
        let req = wp
            .request(&prepared, &personal, &dev, &access(), CREATED_AT)
            .unwrap();
        let auth = decode_key(Some(testing::WEB_PUSH_KEYS.1)).unwrap();
        let decrypted = decrypt(&req.body, &device_key(), &auth);
        let parsed: serde_json::Value = serde_json::from_slice(&decrypted).unwrap();
        assert_eq!(parsed["notification"]["title"], "Encrypted web alert");
        assert_eq!(parsed["mutable"], true);
        assert_eq!(
            parsed["notification"]["data"]["sous_push"]["sealed"],
            "opaque-backend-blob"
        );
    }
}
