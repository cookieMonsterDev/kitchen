//! Huawei HarmonyOS 5+ (HarmonyOS Next) Push Kit v3 provider.

use std::{borrow::Cow, collections::HashMap, time::Duration};

use bytes::Bytes;
use http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{AUTHORIZATION, CONTENT_TYPE},
    uri::PathAndQuery,
};
use serde::Deserialize;

use crate::{
    config::{App, HarmonyosConfig},
    message::{Address, Content, Device},
    model::{Millis, ProviderKind, ReplaceId},
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

use super::{
    About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
    Provider, Scope, TargetKey, Variant, address_of, authority, check_limit, documented,
    json::{push_field, push_fields, push_name, push_number, push_string},
    push_sous_push, status_words, text_with_subtitle_of, words_of,
};

/// Maximum message body size in bytes, excluding `target`.
const LIMIT: usize = 4096;

/// Maximum HarmonyOS TTL: 15 days (`1296000` seconds).
const MAX_TTL_SECONDS: i64 = 15 * 24 * 60 * 60;

/// Worst-case length of `,"pushOptions":{"ttl":1296000}` appended before the closing `}`.
const MAX_PUSH_OPTIONS_LEN: usize = r#","pushOptions":{"ttl":1296000}"#.len();

/// Maximum `badge.setNum` accepted by HarmonyOS Push Kit v3.
const MAX_BADGE: u32 = 99;

/// Custom HTTP header selecting HarmonyOS Push Kit scenario (`0` notification, `6` background).
const PUSH_TYPE_HEADER: HeaderName = HeaderName::from_static("push-type");

/// Canonical HarmonyOS 5+ notification categories (`push-type: 0`).
const CATEGORIES: &[&str] = &[
    "IM",
    "VoIP",
    "MISS_CALL",
    "SUBSCRIPTION",
    "TRAVEL",
    "HEALTH",
    "WORK",
    "ACCOUNT",
    "EXPRESS",
    "FINANCE",
    "DEVICE_REMINDER",
    "MAIL",
    "MARKETING",
];

/// Documented HarmonyOS Push Kit v3 response codes.
const WORDS: &[&str] = &[
    "80000000", "80100000", "80100001", "80100003", "80100022", "80100024", "80200001", "80200005",
    "80300002", "80300007", "80300008", "80300010", "80300029", "80300030", "80300036", "80300037",
    "81000001",
];

/// Documented per-token reason keys inside `illegalTokens` for `80100000` and `80300007`.
const TOKEN_REASONS: &[&str] = &[
    "tokenFormatError",
    "tokenPlatformNotSupport",
    "noRight",
    "noPushTypeRight",
    "appinfoError",
    "disableSendHuaweiMsgBecauseOfPenalty",
    "noRightToSendThisLiveNotificationEvent",
    "countryNotSupport",
    "notSupportPlayVoice",
    "differentImgVerifyPolicy",
    "atomicUnableSendUnsubscribedMsg",
];

/// Longer `requestId` values are ignored so provider replies cannot bloat storage.
const MAX_REQUEST_ID_LEN: usize = 255;

/// Derives a deterministic HarmonyOS `notifyId` (`0..=2_147_483_647`) from a [`ReplaceId`].
pub fn notify_id(replace_id: ReplaceId) -> u32 {
    let bytes = [
        replace_id.0[0],
        replace_id.0[1],
        replace_id.0[2],
        replace_id.0[3],
    ];
    u32::from_be_bytes(bytes) & 0x7fff_ffff
}

pub struct Harmonyos {
    path: PathAndQuery,
    default_category: Box<str>,
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
    target: Target,
}

impl Harmonyos {
    pub fn new(app: &App, config: &HarmonyosConfig) -> Self {
        let path = format!("/v3/{}/messages:send", config.project_id);
        Self {
            path: path.parse().expect("a project ID fits in a path"),
            default_category: config.category.clone(),
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
            target: Target {
                key: TargetKey {
                    app: app.name.clone(),
                    provider: ProviderKind::Harmonyos,
                    scope: "".into(),
                },
                authority: authority(&config.url),
                alpn: Alpn::H2OrHttp1,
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

impl Provider for Harmonyos {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Harmonyos
    }

    fn prepare(
        &self,
        content: &Content,
        about: &About<'_>,
        variant: Variant,
    ) -> Result<Prepared, Refusal> {
        let extras = content.extras.as_deref();
        if extras.is_some_and(|extras| extras.activity.is_some()) {
            return Err(Reason::NotSupported.into());
        }
        let is_silent = extras.is_some_and(|extras| extras.is_silent);
        let is_background = is_silent || variant.is_sealed;
        let language = variant.language.as_deref();
        let grouped_body = variant
            .grouped
            .map(|count| self.grouped_text.render(language, count));
        let (body, insert_at, sealed_plain, sealed_len) = if variant.is_sealed && !is_silent {
            let (plain, field_len) =
                crate::sealing::prepare_sealed(content, language, grouped_body.as_deref(), true)?;
            let neutral = self.neutral_text.text(language);
            let (body, insert_at) = build_sealed_background(about, neutral);
            (body, insert_at, plain, field_len)
        } else if is_silent {
            let (body, insert_at) = build_background(content, about, extras);
            (body, insert_at, None, 0)
        } else {
            let category = resolve_category(about.category, &self.default_category);
            let (body, insert_at) = build_notification(
                content,
                about,
                category,
                language,
                grouped_body.as_deref(),
                extras,
            );
            (body, insert_at, None, 0)
        };
        let token_overhead = if is_background && self.needed.token_len > 0 {
            self.needed.token_len + 4
        } else {
            self.needed.token_len
        };
        let size = body.len() + MAX_PUSH_OPTIONS_LEN + token_overhead + sealed_len;
        check_limit(size, LIMIT)?;
        let push_type = HeaderValue::from_static(if is_background { "6" } else { "0" });
        let headers = [
            (CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (PUSH_TYPE_HEADER, push_type),
        ]
        .into_iter()
        .collect();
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

    fn shared(&self, prepared: &Prepared, now: Millis) -> (HeaderMap, Bytes) {
        let body = with_target_and_ttl(&prepared.body, prepared.expires_at, now, None);
        (prepared.headers.clone(), body)
    }

    fn request(
        &self,
        prepared: &Prepared,
        personal: &Personal<'_>,
        device: &Device,
        access: &Access,
        now: Millis,
    ) -> Result<PushRequest, Refusal> {
        let Address::Harmonyos { token } = address_of(device)? else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        let is_background = prepared
            .headers
            .get(&PUSH_TYPE_HEADER)
            .is_some_and(|value| value == "6");
        let sealed = crate::sealing::seal_for_device(prepared, personal, device)?;
        let personal = Personal {
            sealed: sealed.as_deref(),
            ..*personal
        };
        let personalized = personal.write(&prepared.body, prepared.insert_at, is_background);
        let body = with_target_and_ttl(&personalized, prepared.expires_at, now, Some(token));
        let mut headers = prepared.headers.clone();
        headers.insert(AUTHORIZATION, access.authorization.clone());
        Ok(PushRequest {
            path: self.path.clone(),
            headers,
            body,
        })
    }

    fn outcome(&self, answer: &Answer, device: &Device, _: Option<Millis>, now: Millis) -> Outcome {
        let device_token = match device.address.as_ref() {
            Some(Address::Harmonyos { token }) => Some(&**token),
            _ => None,
        };
        let parsed = serde_json::from_slice::<HarmonyResponse<'_>>(&answer.body).ok();
        if let Some(response) = parsed
            && let Some(code) = documented(WORDS, response.code)
        {
            let words = Cow::Borrowed(code);
            let provider_id = request_id(response.request_id);
            return match code {
                "80000000" => Outcome::Accepted { provider_id },
                "80100000" | "80300007" => {
                    token_map_outcome(response.msg, device_token, provider_id, words)
                }
                "80100001" | "80100003" | "80100022" | "80100024" | "80300010" | "80300030"
                | "80300036" => Outcome::failed(Reason::RequestRefused, words),
                "80200005" => Outcome::Refused {
                    reason: Reason::CredentialsRefused,
                    answer: words,
                    needs_new_token: true,
                },
                "80200001" | "80300002" | "80300037" => {
                    Outcome::refused(Reason::CredentialsRefused, words)
                }
                "80300008" => Outcome::failed(Reason::PayloadTooLarge, words),
                "80300029" => {
                    let wait = Backoff::doubling(Duration::from_secs(60)).as_asked(answer, now);
                    Outcome::later(wait, Reason::ProviderThrottled, Scope::Target, words)
                }
                "81000001" => Outcome::unavailable(answer, words, now),
                _ => Outcome::failed(Reason::UnexpectedAnswer, words),
            };
        }

        let words = words_of(None, answer);
        match answer.status.as_u16() {
            401 => Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer: words,
                needs_new_token: true,
            },
            404 => Outcome::refused(Reason::CredentialsRefused, words),
            429 | 503 => {
                let wait = Backoff::doubling(Duration::from_secs(60)).as_asked(answer, now);
                Outcome::later(wait, Reason::ProviderThrottled, Scope::Target, words)
            }
            500.. => Outcome::unavailable(answer, words, now),
            _ => Outcome::failed(Reason::UnexpectedAnswer, status_words(answer)),
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        match address_of(device)? {
            Address::Harmonyos { .. } => Ok(self.target.key.clone()),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, _: &TargetKey) -> Target {
        self.target.clone()
    }
}

#[derive(Deserialize)]
struct HarmonyResponse<'a> {
    code: &'a str,
    #[serde(default)]
    msg: Option<&'a str>,
    #[serde(default, rename = "requestId")]
    request_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct TokenMapMsg {
    #[serde(default)]
    success: u32,
    #[serde(default, rename = "illegalTokens")]
    illegal_tokens: HashMap<String, Vec<String>>,
}

/// Maps HarmonyOS v3 `80100000` / `80300007` per-token reason entries to outcomes.
fn token_map_outcome(
    msg: Option<&str>,
    device_token: Option<&str>,
    provider_id: Option<Box<str>>,
    code_words: Cow<'static, str>,
) -> Outcome {
    let parsed = msg.and_then(|raw| serde_json::from_str::<TokenMapMsg>(raw).ok());
    let Some(map) = parsed else {
        return Outcome::invalid(Reason::AddressInvalid, code_words);
    };
    let found_reason = device_token.and_then(|token| {
        map.illegal_tokens
            .iter()
            .find(|(_, tokens)| tokens.iter().any(|bad| bad == token))
            .map(|(reason, _)| reason.as_str())
    });
    let Some(reason) = found_reason else {
        if map.success > 0 {
            return Outcome::Accepted { provider_id };
        }
        return Outcome::invalid(Reason::AddressInvalid, code_words);
    };
    let Some(word) = documented(TOKEN_REASONS, reason) else {
        return Outcome::invalid(Reason::AddressInvalid, code_words);
    };
    let words = Cow::Borrowed(word);
    match word {
        "tokenFormatError" | "tokenPlatformNotSupport" => Outcome::gone(words),
        // `noRight` can mean another project or a token predating HarmonyOS 5 upgrade: never
        // delete automatically, count toward `many_invalid_addresses`.
        "noRight" => Outcome::invalid(Reason::AddressOfOtherApp, words),
        "noPushTypeRight"
        | "appinfoError"
        | "disableSendHuaweiMsgBecauseOfPenalty"
        | "noRightToSendThisLiveNotificationEvent" => {
            Outcome::refused(Reason::CredentialsRefused, words)
        }
        "countryNotSupport"
        | "notSupportPlayVoice"
        | "differentImgVerifyPolicy"
        | "atomicUnableSendUnsubscribedMsg" => Outcome::failed(Reason::RequestRefused, words),
        _ => Outcome::invalid(Reason::AddressInvalid, code_words),
    }
}

fn request_id(id: Option<&str>) -> Option<Box<str>> {
    id.filter(|id| !id.is_empty() && id.len() <= MAX_REQUEST_ID_LEN)
        .map(Into::into)
}

fn resolve_category<'a>(message_category: Option<&str>, default_category: &'a str) -> &'a str {
    if let Some(requested) = message_category
        && let Some(&canonical) = CATEGORIES
            .iter()
            .find(|known| known.eq_ignore_ascii_case(requested))
    {
        return canonical;
    }
    default_category
}

fn with_target_and_ttl(body: &[u8], expires_at: Millis, now: Millis, token: Option<&str>) -> Bytes {
    let seconds = ((expires_at - now) / 1000).clamp(0, MAX_TTL_SECONDS);
    let prefix = &body[..body.len() - 1];
    let extra = token.map_or(0, |token| token.len() + 24) + MAX_PUSH_OPTIONS_LEN + 1;
    let mut out = Vec::with_capacity(prefix.len() + extra);
    out.extend_from_slice(prefix);
    if let Some(token) = token {
        out.extend_from_slice(br#","target":{"token":["#);
        push_string(&mut out, token);
        out.extend_from_slice(b"]}");
    }
    out.extend_from_slice(b",\"pushOptions\":{\"ttl\":");
    out.extend_from_slice(seconds.to_string().as_bytes());
    out.extend_from_slice(b"}}");
    out.into()
}

/// Builds `{"payload":{"notification":{...}}}` and returns the byte offset inside `sous_push`
/// (unescaped JSON object inside `clickAction.data`) where [`Personal::write`] splices per-device
/// fields.
fn build_notification(
    content: &Content,
    about: &About<'_>,
    category: &str,
    language: Option<&str>,
    grouped_body: Option<&str>,
    extras: Option<&crate::message::Extras>,
) -> (Vec<u8>, usize) {
    let resolved = crate::templates::resolve_texts(content, language);
    let combined = text_with_subtitle_of(resolved.subtitle, resolved.text);
    let (title, body_text) = match grouped_body {
        Some(grouped) => (
            Cow::Borrowed(resolved.title.unwrap_or(grouped)),
            Cow::Borrowed(grouped),
        ),
        None => {
            let title = resolved
                .title
                .map(Cow::Borrowed)
                .or_else(|| combined.clone())
                .unwrap_or(Cow::Borrowed(" "));
            let text = combined
                .or_else(|| resolved.title.map(Cow::Borrowed))
                .unwrap_or(Cow::Borrowed(" "));
            (title, text)
        }
    };

    let mut body = Vec::with_capacity(content.size() + 360);
    body.extend_from_slice(br#"{"payload":{"notification":{"#);
    push_field(&mut body, "category", category);
    push_field(&mut body, "title", &title);
    push_field(&mut body, "body", &body_text);
    push_number(&mut body, "notifyId", notify_id(about.replace_id));
    push_field(&mut body, "appMessageId", &about.id.to_string());
    if let Some(badge) = extras.and_then(|extras| extras.badge) {
        push_name(&mut body, "badge");
        body.push(b'{');
        push_number(&mut body, "setNum", badge.min(MAX_BADGE));
        body.push(b'}');
    }
    if let Some(sound) = extras.and_then(|extras| extras.sound.as_deref()) {
        push_field(&mut body, "sound", sound);
    }
    push_name(&mut body, "clickAction");
    body.push(b'{');
    push_number(&mut body, "actionType", 0);
    push_name(&mut body, "data");
    body.push(b'{');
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
    body.extend_from_slice(b"}}}}}");
    (body, insert_at)
}

/// Builds `{"payload":{"extraData":"{...}"}}` for a sealed HarmonyOS notification (`push-type: 6`)
/// so the app decrypts `sous_push.sealed` on device and falls back to `sous_push.neutral`.
fn build_sealed_background(about: &About<'_>, neutral_text: &str) -> (Vec<u8>, usize) {
    let mut data = Vec::with_capacity(neutral_text.len() + 160);
    data.extend_from_slice(br#"{"sous_push":{"#);
    push_field(&mut data, "id", &about.id.to_string());
    push_field(&mut data, "replace_id", &about.replace_id.text());
    if let Some(category) = about.category {
        push_field(&mut data, "category", category);
    }
    push_field(&mut data, "neutral", neutral_text);
    let sous_insert_at = data.len();
    data.extend_from_slice(b"}}");

    let prefix = std::str::from_utf8(&data[..sous_insert_at]).expect("JSON is UTF-8");
    let suffix = std::str::from_utf8(&data[sous_insert_at..]).expect("JSON is UTF-8");
    let mut body = Vec::with_capacity(data.len() + 64);
    body.extend_from_slice(br#"{"payload":{"extraData":""#);
    push_escaped_inner(&mut body, prefix);
    let insert_at = body.len();
    push_escaped_inner(&mut body, suffix);
    body.extend_from_slice(br#""}}"#);
    (body, insert_at)
}

/// Builds `{"payload":{"extraData":"{...}"}}` for `push-type: 6` background messages and returns
/// the byte offset inside the escaped JSON string where [`Personal::write`] splices per-device
/// fields.
fn build_background(
    content: &Content,
    about: &About<'_>,
    extras: Option<&crate::message::Extras>,
) -> (Vec<u8>, usize) {
    let mut data = Vec::with_capacity(content.data.as_ref().map_or(0, |d| d.get().len()) + 160);
    data.push(b'{');
    push_name(&mut data, "sous_push");
    let sous_insert_at = push_sous_push(
        &mut data,
        about.id,
        content.link.as_deref(),
        extras,
        false,
        false,
        true,
    );
    if let Some(fields) = &content.data {
        push_fields(&mut data, fields);
    }
    data.push(b'}');

    let prefix = std::str::from_utf8(&data[..sous_insert_at]).expect("JSON is UTF-8");
    let suffix = std::str::from_utf8(&data[sous_insert_at..]).expect("JSON is UTF-8");
    let mut body = Vec::with_capacity(data.len() + 64);
    body.extend_from_slice(br#"{"payload":{"extraData":""#);
    push_escaped_inner(&mut body, prefix);
    let insert_at = body.len();
    push_escaped_inner(&mut body, suffix);
    body.extend_from_slice(br#""}}"#);
    (body, insert_at)
}

fn push_escaped_inner(out: &mut Vec<u8>, text: &str) {
    let mut quoted = Vec::with_capacity(text.len() + 16);
    push_string(&mut quoted, text);
    out.extend_from_slice(&quoted[1..quoted.len() - 1]);
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, sync::Arc};

    use serde_json::{Value, json};

    use super::*;
    use crate::{
        config::TrackingConfig,
        crypto::jwt::RsaKey,
        message::{Action, Activity, ActivityEvent, Extras},
        model::{Platform, ReplaceId},
        providers::testing::{
            CREATED_AT, about, access, answer, assert_hides, assert_previewed, content, head_of,
        },
        testing::APP,
    };

    fn harmony_config() -> HarmonyosConfig {
        HarmonyosConfig {
            project_id: "harmony-shop-example".into(),
            key_id: "harmony-key-01".into(),
            sub_account: "100200300400".into(),
            key: Arc::new(RsaKey::generate()),
            client_id: None,
            category: "MARKETING".into(),
            receipts: None,
            max_connections: NonZeroU32::new(8).unwrap(),
            url: "https://push-api.cloud.huawei.com".parse().unwrap(),
        }
    }

    fn harmony_app() -> App {
        App {
            harmonyos: Some(harmony_config()),
            ..App::for_tests(APP)
        }
    }

    fn provider() -> Harmonyos {
        let app = harmony_app();
        Harmonyos::new(&app, app.harmonyos.as_ref().unwrap())
    }

    fn device() -> Device {
        Device {
            user: "ann".into(),
            id: "mate-70".into(),
            platform: Platform::Harmonyos,
            address: Some(Address::Harmonyos {
                token: "MAAALgE4G98BAAAA-harmony-token-1".into(),
            }),
            removed: None,
            language: None,
            time_zone: None,
            registered_at: CREATED_AT,
            encryption: None,
            is_confirmed: true,
        }
    }

    #[test]
    fn notify_id_is_deterministic_and_in_range() {
        let first = ReplaceId::of(&APP.into(), "order-42");
        let second = ReplaceId::of(&APP.into(), "order-42");
        let other = ReplaceId::of(&APP.into(), "order-43");
        let id = notify_id(first);
        assert_eq!(id, notify_id(second));
        assert_ne!(id, notify_id(other));
        assert!(id <= i32::MAX as u32);
    }

    #[test]
    fn builds_notification_request_matching_preview() {
        let provider = provider();
        let mut msg = content(json!({
            "title": "Order ready",
            "subtitle": "Counter 2",
            "text": "Pickup before 18:00",
            "link": "https://shop.example/orders/42",
            "data": { "order": "42" },
        }));
        msg.extras = Some(Box::new(Extras {
            image: Some("https://cdn.shop.example/order.png".into()),
            sound: Some("chime.mp3".into()),
            badge: Some(150),
            actions: vec![Action {
                id: "view".into(),
                title: "View".into(),
                link: None,
            }],
            ..Extras::default()
        }));
        let about = About {
            category: Some("express"),
            ..about()
        };
        let prepared = provider
            .prepare(&msg, &about, Variant::plain(Platform::Harmonyos))
            .unwrap();
        let request = provider
            .request(
                &prepared,
                &Personal::default(),
                &device(),
                &access(),
                CREATED_AT,
            )
            .unwrap();

        assert_eq!(
            head_of(&request),
            [
                "POST /v3/harmony-shop-example/messages:send",
                "authorization: Bearer fake",
                "content-type: application/json",
                "push-type: 0",
            ]
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body["target"]["token"],
            json!(["MAAALgE4G98BAAAA-harmony-token-1"])
        );
        assert_eq!(body["pushOptions"]["ttl"], 3600);
        let notif = &body["payload"]["notification"];
        assert_eq!(notif["category"], "EXPRESS");
        assert_eq!(notif["title"], "Order ready");
        assert_eq!(notif["body"], "Counter 2\nPickup before 18:00");
        assert_eq!(notif["notifyId"], notify_id(about.replace_id));
        assert_eq!(notif["appMessageId"], about.id.to_string());
        assert_eq!(notif["badge"], json!({ "setNum": 99 }));
        assert_eq!(notif["sound"], "chime.mp3");
        // Images and buttons are omitted on HarmonyOS 5+.
        assert!(notif.get("image").is_none());
        assert!(notif.get("buttons").is_none());
        assert_eq!(notif["clickAction"]["actionType"], 0);
        assert_eq!(notif["clickAction"]["data"]["order"], "42");
        assert_eq!(
            notif["clickAction"]["data"]["sous_push"]["id"],
            about.id.to_string()
        );
        assert_eq!(
            notif["clickAction"]["data"]["sous_push"]["link"],
            "https://shop.example/orders/42"
        );

        assert_previewed(&provider, &prepared, CREATED_AT, &request, &request.body);
    }

    #[test]
    fn builds_background_message_and_personal_fields() {
        let mut app = harmony_app();
        app.tracking = Some(TrackingConfig {
            key: [5; 32].into(),
        });
        let provider = Harmonyos::new(&app, app.harmonyos.as_ref().unwrap());
        let mut msg = content(json!({ "data": { "sync": "inbox" } }));
        msg.extras = Some(Box::new(Extras {
            is_silent: true,
            ..Extras::default()
        }));
        let about = About {
            expires_at: CREATED_AT + 20 * 24 * 60 * 60 * 1000,
            ..about()
        };
        let prepared = provider
            .prepare(&msg, &about, Variant::plain(Platform::Harmonyos))
            .unwrap();
        let clear = [ReplaceId::of(&APP.into(), "old-1")];
        let track = "t".repeat(crate::tracking::TOKEN_LEN);
        let personal = Personal {
            track: Some(&track),
            clears: &clear,
            activity_token: None,
            sealed: None,
        };
        let request = provider
            .request(&prepared, &personal, &device(), &access(), CREATED_AT)
            .unwrap();
        assert_eq!(
            request.headers.get("push-type").unwrap().to_str().unwrap(),
            "6"
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["pushOptions"]["ttl"], 1_296_000);
        let extra: Value =
            serde_json::from_str(body["payload"]["extraData"].as_str().unwrap()).unwrap();
        assert_eq!(extra["sync"], "inbox");
        assert_eq!(extra["sous_push"]["silent"], true);
        assert_eq!(extra["sous_push"]["token"], track);
        assert_eq!(extra["sous_push"]["clear"], json!([clear[0].text()]));
    }

    #[test]
    fn rejects_live_activities_and_oversized_payloads() {
        let provider = provider();
        let activity_msg = Content {
            extras: Some(Box::new(Extras {
                activity: Some(Activity {
                    event: ActivityEvent::Start,
                    kind: "Delivery".into(),
                    name: "order-1".into(),
                    channel: None,
                    stores: None,
                    attributes: None,
                    state: serde_json::value::RawValue::from_string("{}".into()).unwrap(),
                    stale_at: None,
                    dismiss_at: None,
                }),
                ..Extras::default()
            })),
            ..Content::default()
        };
        assert_eq!(
            provider
                .prepare(&activity_msg, &about(), Variant::plain(Platform::Harmonyos))
                .err()
                .unwrap()
                .reason,
            Reason::NotSupported
        );

        let big = content(json!({ "title": "Hi", "text": "x".repeat(4000) }));
        let err = provider
            .prepare(&big, &about(), Variant::plain(Platform::Harmonyos))
            .err()
            .unwrap();
        assert_eq!(err.reason, Reason::PayloadTooLarge);
        assert_eq!(err.size.unwrap().1, LIMIT);
    }

    #[test]
    fn maps_every_documented_harmonyos_code_and_token_reason() {
        let provider = provider();
        let device = device();
        let token = "MAAALgE4G98BAAAA-harmony-token-1";
        let check = |status, headers: &[(&'static str, &str)], body: &str| {
            provider.outcome(&answer(status, headers, body), &device, None, CREATED_AT)
        };
        let with_reason = |code: &str, reason: &str| {
            let msg = json!({
                "illegalTokens": { reason: [token] },
                "success": 0,
                "failure": 1,
            })
            .to_string();
            json!({ "code": code, "msg": msg, "requestId": "req-1" }).to_string()
        };

        assert_eq!(
            check(
                200,
                &[],
                r#"{"code":"80000000","msg":"Success","requestId":"req-99"}"#
            ),
            Outcome::Accepted {
                provider_id: Some("req-99".into()),
            }
        );

        for reason in ["tokenFormatError", "tokenPlatformNotSupport"] {
            assert_eq!(
                check(200, &[], &with_reason("80100000", reason)),
                Outcome::gone(Cow::Borrowed(reason)),
                "{reason}"
            );
            assert_eq!(
                check(200, &[], &with_reason("80300007", reason)),
                Outcome::gone(Cow::Borrowed(reason)),
                "{reason}"
            );
        }

        assert_eq!(
            check(200, &[], &with_reason("80300007", "noRight")),
            Outcome::invalid(Reason::AddressOfOtherApp, Cow::Borrowed("noRight"))
        );

        for reason in [
            "noPushTypeRight",
            "appinfoError",
            "disableSendHuaweiMsgBecauseOfPenalty",
            "noRightToSendThisLiveNotificationEvent",
        ] {
            assert_eq!(
                check(200, &[], &with_reason("80300007", reason)),
                Outcome::refused(Reason::CredentialsRefused, Cow::Borrowed(reason)),
                "{reason}"
            );
        }

        for reason in [
            "countryNotSupport",
            "notSupportPlayVoice",
            "differentImgVerifyPolicy",
            "atomicUnableSendUnsubscribedMsg",
        ] {
            assert_eq!(
                check(200, &[], &with_reason("80100000", reason)),
                Outcome::failed(Reason::RequestRefused, Cow::Borrowed(reason)),
                "{reason}"
            );
        }

        for code in [
            "80100001", "80100003", "80100022", "80100024", "80300010", "80300030", "80300036",
        ] {
            let body = format!(r#"{{"code":"{code}","msg":"bad"}}"#);
            assert_eq!(
                check(200, &[], &body),
                Outcome::failed(Reason::RequestRefused, Cow::Borrowed(code)),
                "{code}"
            );
        }

        assert_eq!(
            check(401, &[], r#"{"code":"80200005","msg":"JWT expired"}"#),
            Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer: Cow::Borrowed("80200005"),
                needs_new_token: true,
            }
        );

        for code in ["80200001", "80300002", "80300037"] {
            let body = format!(r#"{{"code":"{code}","msg":"denied"}}"#);
            assert_eq!(
                check(403, &[], &body),
                Outcome::refused(Reason::CredentialsRefused, Cow::Borrowed(code)),
                "{code}"
            );
        }

        assert_eq!(
            check(400, &[], r#"{"code":"80300008","msg":"too large"}"#),
            Outcome::failed(Reason::PayloadTooLarge, Cow::Borrowed("80300008"))
        );

        assert!(matches!(
            check(200, &[], r#"{"code":"80300029","msg":"test freq"}"#),
            Outcome::Later {
                reason: Reason::ProviderThrottled,
                scope: Scope::Target,
                ..
            }
        ));
        assert!(matches!(
            check(500, &[], r#"{"code":"81000001","msg":"internal"}"#),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                ..
            }
        ));
        assert!(matches!(
            check(503, &[], ""),
            Outcome::Later {
                reason: Reason::ProviderThrottled,
                scope: Scope::Target,
                ..
            }
        ));
    }

    #[test]
    fn hides_provider_body_secrets_from_outcomes() {
        let provider = provider();
        let secret = "hunter2";
        let bodies = [
            format!(r#"{{"code":"80300007","msg":"{secret}"}}"#),
            format!(r#"{{"code":"{secret}","msg":"{secret}"}}"#),
            secret.to_owned(),
        ];
        assert_hides(&provider, &device(), secret, &bodies);
    }
}
