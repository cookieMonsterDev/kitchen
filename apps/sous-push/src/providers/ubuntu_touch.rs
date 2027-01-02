//! Ubuntu Touch (UBports) push provider (`push.ubports.com`).

use std::{borrow::Cow, time::Duration};

use bytes::Bytes;
use http::{
    HeaderMap, HeaderValue,
    header::{CONTENT_LENGTH, CONTENT_TYPE},
    uri::PathAndQuery,
};
use serde::Deserialize;

use crate::{
    config::{App, UbuntuTouchConfig},
    message::{Address, Content, Device},
    model::{Millis, ProviderKind, Urgency, timestamp},
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

use super::{
    About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
    Provider, Scope, TargetKey, Variant, address_of, authority, check_limit, documented,
    json::{push_bool, push_field, push_fields, push_name, push_number, push_string},
    push_sous_push, status_words, text_with_subtitle_of, words_of,
};

/// Conservative limit for `data` per UBports documentation (2 KiB; server code checks 4096 bytes).
const DATA_LIMIT: usize = 2048;

/// Maximum serialized HTTP request body accepted by `lomiri-push-service`.
const REQUEST_LIMIT: usize = 6144;

/// Default expiry added when a message has no future expiry (1 day).
const DEFAULT_EXPIRY_MS: Millis = 24 * 60 * 60 * 1000;

/// Minimum future offset so `expires_in: 0` messages are not rejected as past expiration.
const MIN_FUTURE_MS: Millis = 60 * 1000;

/// Documented UBports `lomiri-push-service` JSON error labels.
const WORDS: &[&str] = &[
    "invalid-request",
    "io-error",
    "unknown-token",
    "unauthorized",
    "too-many-pending",
    "internal",
    "unavailable",
];

pub struct UbuntuTouch {
    app_id: Box<str>,
    default_action: Option<Box<str>>,
    clear_pending: bool,
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
    target: Target,
}

impl UbuntuTouch {
    pub fn new(app: &App, config: &UbuntuTouchConfig) -> Self {
        let default_action = default_action_uri(&config.app_id);
        Self {
            app_id: config.app_id.clone(),
            default_action,
            clear_pending: config.clear_pending,
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
            target: Target {
                key: TargetKey {
                    app: app.name.clone(),
                    provider: ProviderKind::UbuntuTouch,
                    scope: "".into(),
                },
                authority: authority(&config.url),
                alpn: Alpn::Http1,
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

impl Provider for UbuntuTouch {
    fn kind(&self) -> ProviderKind {
        ProviderKind::UbuntuTouch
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
        let language = variant.language.as_deref();
        let grouped_body = variant
            .grouped
            .map(|count| self.grouped_text.render(language, count));
        let (body, insert_at, data_len, sealed_plain, sealed_len) = if variant.is_sealed
            && !is_silent
        {
            let (plain, field_len) =
                crate::sealing::prepare_sealed(content, language, grouped_body.as_deref(), false)?;
            let neutral = self.neutral_text.text(language);
            let (body, insert_at, data_len) = self.build_sealed_body(about, neutral);
            (body, insert_at, data_len, plain, field_len)
        } else {
            let (body, insert_at, data_len) =
                self.build_body(content, about, language, grouped_body.as_deref(), extras);
            (body, insert_at, data_len, None, 0)
        };
        let size = data_len + self.needed.token_len + sealed_len;
        check_limit(size, DATA_LIMIT)?;
        let headers = [(CONTENT_TYPE, HeaderValue::from_static("application/json"))]
            .into_iter()
            .collect();
        Ok(Prepared {
            id: about.id,
            expires_at: about.expires_at,
            body: body.into(),
            insert_at,
            headers,
            size,
            limit: DATA_LIMIT,
            sealed_plain,
        })
    }

    fn shared(&self, prepared: &Prepared, now: Millis) -> (HeaderMap, Bytes) {
        let body = with_expire_and_token(&prepared.body, prepared.expires_at, now, None);
        (prepared.headers.clone(), body)
    }

    fn request(
        &self,
        prepared: &Prepared,
        personal: &Personal<'_>,
        device: &Device,
        _: &Access,
        now: Millis,
    ) -> Result<PushRequest, Refusal> {
        let Address::UbuntuTouch { token } = address_of(device)? else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        let sealed = crate::sealing::seal_for_device(prepared, personal, device)?;
        let personal = Personal {
            sealed: sealed.as_deref(),
            ..*personal
        };
        let personalized = personal.write(&prepared.body, prepared.insert_at, false);
        let body = with_expire_and_token(&personalized, prepared.expires_at, now, Some(token));
        check_limit(body.len(), REQUEST_LIMIT)?;
        let mut headers = prepared.headers.clone();
        headers.insert(CONTENT_LENGTH, body.len().into());
        Ok(PushRequest {
            path: PathAndQuery::from_static("/notify"),
            headers,
            body,
        })
    }

    fn outcome(&self, answer: &Answer, _: &Device, _: Option<Millis>, now: Millis) -> Outcome {
        if answer.status == 200 {
            return Outcome::Accepted { provider_id: None };
        }
        let parsed = serde_json::from_slice::<UbportsError<'_>>(&answer.body).ok();
        let word = parsed
            .as_ref()
            .and_then(|err| err.error)
            .and_then(|label| documented(WORDS, label));
        let words = words_of(word, answer);
        let message = parsed.as_ref().and_then(|err| err.message);

        match answer.status.as_u16() {
            400 => match word {
                Some("unknown-token") => Outcome::gone(words),
                Some("io-error") => Outcome::unavailable(answer, words, now),
                Some("invalid-request") => {
                    if message.is_some_and(is_past_expiration) {
                        Outcome::failed(Reason::Expired, words)
                    } else if message.is_some_and(is_too_large) {
                        Outcome::failed(Reason::PayloadTooLarge, words)
                    } else {
                        Outcome::failed(Reason::RequestRefused, words)
                    }
                }
                _ => Outcome::failed(Reason::RequestRefused, words),
            },
            // Token does not belong to `appid`: keep the device and count toward the credential
            // alert because `app_id` in the configuration is likely wrong.
            401 => Outcome::invalid(Reason::AddressOfOtherApp, words),
            405 | 411 | 415 => Outcome::failed(Reason::RequestRefused, words),
            413 => match word {
                Some("too-many-pending") => Outcome::failed(Reason::DeviceThrottled, words),
                _ => Outcome::failed(Reason::PayloadTooLarge, words),
            },
            429 => {
                let wait = Backoff::doubling(Duration::from_secs(60)).as_asked(answer, now);
                Outcome::later(wait, Reason::ProviderThrottled, Scope::Target, words)
            }
            300..400 => Outcome::failed(Reason::EndpointRedirected, words),
            500.. => Outcome::unavailable(answer, words, now),
            _ => Outcome::failed(Reason::UnexpectedAnswer, status_words(answer)),
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        match address_of(device)? {
            Address::UbuntuTouch { .. } => Ok(self.target.key.clone()),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, _: &TargetKey) -> Target {
        self.target.clone()
    }
}

impl UbuntuTouch {
    /// Builds the sealed outer JSON with neutral fallback card summary and `data.message.sous_push`
    /// ready for `sealed`, `token` and `clear`. No plaintext appears outside `sous_push.sealed`.
    fn build_sealed_body(&self, about: &About<'_>, neutral_text: &str) -> (Vec<u8>, usize, usize) {
        let replace_tag = about.replace_id.text();
        let mut body = Vec::with_capacity(neutral_text.len() + 320);
        body.push(b'{');
        push_field(&mut body, "appid", &self.app_id);
        push_field(&mut body, "replace_tag", &replace_tag);
        if self.clear_pending {
            push_bool(&mut body, "clear_pending", true);
        }
        push_name(&mut body, "data");
        let data_start = body.len();
        body.push(b'{');
        push_name(&mut body, "message");
        body.push(b'{');
        push_name(&mut body, "sous_push");
        let insert_at = push_sous_push(&mut body, about.id, None, None, false, false, false);
        body.push(b'}');

        push_name(&mut body, "notification");
        body.push(b'{');
        push_field(&mut body, "tag", &replace_tag);
        push_name(&mut body, "card");
        body.push(b'{');
        push_field(&mut body, "summary", neutral_text);
        if let Some(action) = self.default_action.as_deref() {
            push_name(&mut body, "actions");
            body.push(b'[');
            push_string(&mut body, action);
            body.push(b']');
        }
        let seconds = (about.id.created_at() / 1000).max(0);
        push_name(&mut body, "timestamp");
        body.extend_from_slice(seconds.to_string().as_bytes());
        push_bool(&mut body, "persist", true);
        push_bool(&mut body, "popup", true);
        body.push(b'}');
        if about.urgency != Urgency::Low {
            push_bool(&mut body, "sound", true);
            push_bool(&mut body, "vibrate", true);
        }
        body.push(b'}');

        body.push(b'}');
        let data_len = body.len() - data_start;
        body.push(b'}');
        (body, insert_at, data_len)
    }

    /// Builds the shared outer JSON (without `expire_on` and `token`), returning `(body, insert_at,
    /// data_len)` where `insert_at` sits before the closing `}` of `data.message.sous_push`.
    fn build_body(
        &self,
        content: &Content,
        about: &About<'_>,
        language: Option<&str>,
        grouped_body: Option<&str>,
        extras: Option<&crate::message::Extras>,
    ) -> (Vec<u8>, usize, usize) {
        let is_silent = extras.is_some_and(|extras| extras.is_silent);
        let replace_tag = about.replace_id.text();
        let mut body = Vec::with_capacity(content.size() + 360);
        body.push(b'{');
        push_field(&mut body, "appid", &self.app_id);
        push_field(&mut body, "replace_tag", &replace_tag);
        if self.clear_pending {
            push_bool(&mut body, "clear_pending", true);
        }
        push_name(&mut body, "data");
        let data_start = body.len();
        body.push(b'{');
        push_name(&mut body, "message");
        body.push(b'{');
        push_name(&mut body, "sous_push");
        let insert_at = push_sous_push(
            &mut body,
            about.id,
            content.link.as_deref(),
            extras,
            false,
            false,
            is_silent,
        );
        if let Some(fields) = &content.data {
            push_fields(&mut body, fields);
        }
        body.push(b'}');

        if !is_silent {
            let resolved = crate::templates::resolve_texts(content, language);
            let (summary, card_body) = if let Some(grouped) = grouped_body {
                match resolved.title.filter(|title| !title.is_empty()) {
                    Some(title) => (title, Some(Cow::Borrowed(grouped))),
                    None => (grouped, None),
                }
            } else {
                let title = resolved.title.filter(|text| !text.is_empty());
                let subtitle = resolved.subtitle.filter(|text| !text.is_empty());
                let text = resolved.text.filter(|text| !text.is_empty());
                match (title, subtitle) {
                    (Some(title), _) => (title, text_with_subtitle_of(subtitle, text)),
                    (None, Some(subtitle)) => (subtitle, text.map(Cow::Borrowed)),
                    (None, None) => (text.unwrap_or(" "), None),
                }
            };

            push_name(&mut body, "notification");
            body.push(b'{');
            push_field(&mut body, "tag", &replace_tag);
            push_name(&mut body, "card");
            body.push(b'{');
            push_field(&mut body, "summary", summary);
            if let Some(text) = card_body {
                push_field(&mut body, "body", &text);
            }
            if let Some(action) = content.link.as_deref().or(self.default_action.as_deref()) {
                push_name(&mut body, "actions");
                body.push(b'[');
                push_string(&mut body, action);
                body.push(b']');
            }
            let seconds = (about.id.created_at() / 1000).max(0);
            push_name(&mut body, "timestamp");
            body.extend_from_slice(seconds.to_string().as_bytes());
            push_bool(&mut body, "persist", true);
            push_bool(&mut body, "popup", true);
            body.push(b'}');

            if let Some(sound) = extras.and_then(|extras| extras.sound.as_deref()) {
                push_field(&mut body, "sound", sound);
            } else if about.urgency != Urgency::Low {
                push_bool(&mut body, "sound", true);
            }
            if about.urgency != Urgency::Low {
                push_bool(&mut body, "vibrate", true);
            }
            if let Some(count) = extras.and_then(|extras| extras.badge) {
                push_name(&mut body, "emblem-counter");
                body.push(b'{');
                push_number(&mut body, "count", count);
                push_bool(&mut body, "visible", count > 0);
                body.push(b'}');
            }
            body.push(b'}');
        }

        body.push(b'}');
        let data_len = body.len() - data_start;
        body.push(b'}');
        (body, insert_at, data_len)
    }
}

#[derive(Deserialize)]
struct UbportsError<'a> {
    #[serde(default)]
    error: Option<&'a str>,
    #[serde(default)]
    message: Option<&'a str>,
}

fn is_past_expiration(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("past expiration") || lower.contains("expired")
}

fn is_too_large(message: &str) -> bool {
    message.to_ascii_lowercase().contains("too large")
}

/// Derives `appid://<package>/<hook>/current-user-version` from `<package>_<hook>` (with or without
/// a version suffix), so cards without an explicit `link` remain tappable.
fn default_action_uri(app_id: &str) -> Option<Box<str>> {
    let mut parts = app_id.split('_');
    let package = parts.next().filter(|part| !part.is_empty())?;
    let hook = parts.next().filter(|part| !part.is_empty())?;
    Some(format!("appid://{package}/{hook}/current-user-version").into())
}

/// Computes a strictly future UTC RFC 3339 `expire_on` timestamp for UBports.
fn expire_on_rfc3339(expires_at: Millis, now: Millis) -> String {
    let target = if expires_at <= 0 {
        now.saturating_add(DEFAULT_EXPIRY_MS)
    } else if expires_at <= now {
        now.saturating_add(MIN_FUTURE_MS)
    } else {
        expires_at
    };
    timestamp(target).to_string()
}

/// Splices `expire_on` (and optional `token`) into the outer UBports JSON body.
fn with_expire_and_token(
    body: &[u8],
    expires_at: Millis,
    now: Millis,
    token: Option<&str>,
) -> Bytes {
    let expire_on = expire_on_rfc3339(expires_at, now);
    let extra = expire_on.len() + 20 + token.map_or(0, |token| token.len() + 16);
    let mut out = Vec::with_capacity(body.len() + extra);
    out.push(b'{');
    push_field(&mut out, "expire_on", &expire_on);
    out.push(b',');
    // Skip leading `{` and trailing `}` of `body`.
    out.extend_from_slice(&body[1..body.len() - 1]);
    if let Some(token) = token {
        push_field(&mut out, "token", token);
    }
    out.push(b'}');
    out.into()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use serde_json::{Value, json};

    use super::*;
    use crate::{
        config::TrackingConfig,
        message::{Action, Activity, ActivityEvent, Extras},
        model::{Platform, ReplaceId},
        providers::testing::{
            CREATED_AT, about, access, answer, assert_hides, assert_previewed, content, head_of,
        },
        testing::APP,
    };

    fn ut_config(clear_pending: bool) -> UbuntuTouchConfig {
        UbuntuTouchConfig {
            app_id: "shop.example_shop".into(),
            clear_pending,
            max_connections: NonZeroU32::new(4).unwrap(),
            url: "https://push.ubports.com".parse().unwrap(),
        }
    }

    fn ut_app(clear_pending: bool) -> App {
        App {
            ubuntu_touch: Some(ut_config(clear_pending)),
            ..App::for_tests(APP)
        }
    }

    fn provider() -> UbuntuTouch {
        let app = ut_app(false);
        UbuntuTouch::new(&app, app.ubuntu_touch.as_ref().unwrap())
    }

    fn device() -> Device {
        Device {
            user: "ann".into(),
            id: "ubports-1".into(),
            platform: Platform::UbuntuTouch,
            address: Some(Address::UbuntuTouch {
                token: "LeA4tRQG9hhEkuhngdouoA==".into(),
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
    fn builds_notification_request_with_content_length_and_matching_preview() {
        let provider = provider();
        let mut msg = content(json!({
            "title": "New message",
            "subtitle": "Ada",
            "text": "Are you there?",
            "link": "https://shop.example/chat/7",
            "data": { "thread": "7" },
        }));
        msg.extras = Some(Box::new(Extras {
            image: Some("https://cdn.shop.example/a.png".into()),
            sound: Some("sounds/chime.ogg".into()),
            badge: Some(3),
            actions: vec![Action {
                id: "reply".into(),
                title: "Reply".into(),
                link: None,
            }],
            ..Extras::default()
        }));
        let about = about();
        let prepared = provider
            .prepare(&msg, &about, Variant::plain(Platform::UbuntuTouch))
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

        let expected_len = format!("content-length: {}", request.body.len());
        assert_eq!(
            head_of(&request),
            [
                "POST /notify",
                &expected_len,
                "content-type: application/json",
            ]
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["appid"], "shop.example_shop");
        assert_eq!(body["token"], "LeA4tRQG9hhEkuhngdouoA==");
        assert_eq!(body["expire_on"], "2027-01-01T01:00:00Z");
        assert_eq!(body["replace_tag"], about.replace_id.text());
        assert!(body.get("clear_pending").is_none());

        let data = &body["data"];
        assert_eq!(data["message"]["thread"], "7");
        assert_eq!(data["message"]["sous_push"]["id"], about.id.to_string());
        assert_eq!(
            data["message"]["sous_push"]["link"],
            "https://shop.example/chat/7"
        );
        let notif = &data["notification"];
        assert_eq!(notif["tag"], about.replace_id.text());
        assert_eq!(notif["card"]["summary"], "New message");
        assert_eq!(notif["card"]["body"], "Ada\nAre you there?");
        assert_eq!(
            notif["card"]["actions"],
            json!(["https://shop.example/chat/7"])
        );
        assert_eq!(notif["card"]["persist"], true);
        assert_eq!(notif["card"]["popup"], true);
        assert_eq!(notif["card"]["timestamp"], about.id.created_at() / 1000);
        assert_eq!(notif["sound"], "sounds/chime.ogg");
        assert_eq!(notif["vibrate"], true);
        assert_eq!(
            notif["emblem-counter"],
            json!({ "count": 3, "visible": true })
        );

        assert_previewed(&provider, &prepared, CREATED_AT, &request, &request.body);
    }

    #[test]
    fn defaults_action_uri_sets_clear_pending_and_handles_future_expire_on() {
        let app = ut_app(true);
        let provider = UbuntuTouch::new(&app, app.ubuntu_touch.as_ref().unwrap());
        let msg = content(json!({ "text": "Hello" }));
        // Zero/past expiry must still produce a strictly future UTC expire_on.
        let past_about = About {
            urgency: Urgency::Low,
            expires_at: CREATED_AT,
            ..about()
        };
        let prepared = provider
            .prepare(&msg, &past_about, Variant::plain(Platform::UbuntuTouch))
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
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["clear_pending"], true);
        let expire_on: jiff::Timestamp = body["expire_on"].as_str().unwrap().parse().unwrap();
        assert!(expire_on > timestamp(CREATED_AT));
        assert_eq!(
            body["data"]["notification"]["card"]["actions"],
            json!(["appid://shop.example/shop/current-user-version"])
        );
        // Low urgency omits sound and vibrate when no explicit sound is configured.
        assert!(body["data"]["notification"].get("sound").is_none());
        assert!(body["data"]["notification"].get("vibrate").is_none());

        // Missing/zero expires_at defaults to +1 day.
        let zero_about = About {
            expires_at: 0,
            ..about()
        };
        let prepared = provider
            .prepare(&msg, &zero_about, Variant::plain(Platform::UbuntuTouch))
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
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["expire_on"], "2027-01-02T00:00:00Z");
    }

    #[test]
    fn builds_silent_message_with_personal_fields_and_no_notification_card() {
        let mut app = ut_app(false);
        app.tracking = Some(TrackingConfig {
            key: [3; 32].into(),
        });
        let provider = UbuntuTouch::new(&app, app.ubuntu_touch.as_ref().unwrap());
        let mut msg = content(json!({ "data": { "sync": "inbox" } }));
        msg.extras = Some(Box::new(Extras {
            is_silent: true,
            ..Extras::default()
        }));
        let prepared = provider
            .prepare(&msg, &about(), Variant::plain(Platform::UbuntuTouch))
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
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert!(body["data"].get("notification").is_none());
        assert_eq!(body["data"]["message"]["sync"], "inbox");
        assert_eq!(body["data"]["message"]["sous_push"]["silent"], true);
        assert_eq!(body["data"]["message"]["sous_push"]["token"], track);
        assert_eq!(
            body["data"]["message"]["sous_push"]["clear"],
            json!([clear[0].text()])
        );
    }

    #[test]
    fn rejects_live_activities_and_oversized_data_or_body() {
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
                .prepare(
                    &activity_msg,
                    &about(),
                    Variant::plain(Platform::UbuntuTouch)
                )
                .err()
                .unwrap()
                .reason,
            Reason::NotSupported
        );

        let big = content(json!({ "title": "Hi", "text": "x".repeat(2048) }));
        let err = provider
            .prepare(&big, &about(), Variant::plain(Platform::UbuntuTouch))
            .err()
            .unwrap();
        assert_eq!(err.reason, Reason::PayloadTooLarge);
        assert_eq!(err.size.unwrap().1, DATA_LIMIT);
    }

    #[test]
    fn maps_every_documented_ubports_status_and_error() {
        let provider = provider();
        let device = device();
        let check = |status, headers: &[(&'static str, &str)], body: &str| {
            provider.outcome(&answer(status, headers, body), &device, None, CREATED_AT)
        };

        assert_eq!(
            check(200, &[], r#"{"ok":true}"#),
            Outcome::Accepted { provider_id: None }
        );
        assert_eq!(
            check(
                400,
                &[],
                r#"{"error":"unknown-token","message":"Unknown token"}"#
            ),
            Outcome::gone(Cow::Borrowed("unknown-token"))
        );
        assert!(matches!(
            check(
                400,
                &[],
                r#"{"error":"io-error","message":"Could not read request body"}"#
            ),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                answer: Some(Cow::Borrowed("io-error")),
                ..
            }
        ));
        assert_eq!(
            check(
                400,
                &[],
                r#"{"error":"invalid-request","message":"Past expiration date"}"#
            ),
            Outcome::failed(Reason::Expired, Cow::Borrowed("invalid-request"))
        );
        assert_eq!(
            check(
                400,
                &[],
                r#"{"error":"invalid-request","message":"Data too large"}"#
            ),
            Outcome::failed(Reason::PayloadTooLarge, Cow::Borrowed("invalid-request"))
        );
        assert_eq!(
            check(
                400,
                &[],
                r#"{"error":"invalid-request","message":"Malformed JSON"}"#
            ),
            Outcome::failed(Reason::RequestRefused, Cow::Borrowed("invalid-request"))
        );
        assert_eq!(
            check(
                401,
                &[],
                r#"{"error":"unauthorized","message":"Token does not belong to appid"}"#
            ),
            Outcome::invalid(Reason::AddressOfOtherApp, Cow::Borrowed("unauthorized"))
        );
        for status in [405, 411, 415] {
            assert_eq!(
                check(
                    status,
                    &[],
                    r#"{"error":"invalid-request","message":"bad"}"#
                ),
                Outcome::failed(Reason::RequestRefused, Cow::Borrowed("invalid-request")),
                "{status}"
            );
        }
        // Both meanings of HTTP 413: decided by `error`, not by status.
        assert_eq!(
            check(
                413,
                &[],
                r#"{"error":"invalid-request","message":"Request body too large"}"#
            ),
            Outcome::failed(Reason::PayloadTooLarge, Cow::Borrowed("invalid-request"))
        );
        assert_eq!(
            check(
                413,
                &[],
                r#"{"error":"too-many-pending","message":"Too many pending notifications","extra":{"secret":"hidden"}}"#
            ),
            Outcome::failed(Reason::DeviceThrottled, Cow::Borrowed("too-many-pending"))
        );
        assert!(matches!(
            check(429, &[("retry-after", "90")], ""),
            Outcome::Later {
                reason: Reason::ProviderThrottled,
                scope: Scope::Target,
                wait,
                ..
            } if wait.at_least == Some(Duration::from_secs(90))
        ));
        assert!(matches!(
            check(
                500,
                &[],
                r#"{"error":"internal","message":"Unknown error"}"#
            ),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                answer: Some(Cow::Borrowed("internal")),
                ..
            }
        ));
        assert!(matches!(
            check(
                503,
                &[],
                r#"{"error":"unavailable","message":"Store unavailable"}"#
            ),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                answer: Some(Cow::Borrowed("unavailable")),
                ..
            }
        ));
    }

    #[test]
    fn hides_extra_and_message_secrets_from_outcomes() {
        let provider = provider();
        let secret = "hunter2";
        let bodies = [
            format!(
                r#"{{"error":"too-many-pending","message":"{secret}","extra":{{"text":"{secret}"}}}}"#
            ),
            format!(r#"{{"error":"{secret}","message":"{secret}"}}"#),
            format!(r#"{{"error":"invalid-request","message":"{secret}"}}"#),
            secret.to_owned(),
        ];
        assert_hides(&provider, &device(), secret, &bodies);
    }
}
