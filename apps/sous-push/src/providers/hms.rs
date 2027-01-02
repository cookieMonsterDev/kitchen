//! Huawei HMS Push Kit v1 provider (Android with HMS Core, HarmonyOS 2–4).

use std::{borrow::Cow, time::Duration};

use bytes::Bytes;
use http::{
    HeaderMap, HeaderValue,
    header::{AUTHORIZATION, CONTENT_TYPE},
    uri::PathAndQuery,
};
use serde::Deserialize;

use crate::{
    config::{App, HmsConfig},
    message::{Address, Content, Device},
    model::{Millis, ProviderKind, Urgency},
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

use super::{
    About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
    Provider, Scope, TargetKey, Variant, address_of, authority, check_limit, documented,
    json::{push_bool, push_field, push_fields, push_name, push_number, push_string},
    push_sous_push, status_words, text_with_subtitle_of, words_of,
};

/// Maximum message body size in bytes, excluding `message.token`.
const LIMIT: usize = 4096;

/// Maximum HMS TTL: 15 days (`"1296000s"`).
const MAX_TTL_SECONDS: i64 = 15 * 24 * 60 * 60;

/// Maximum button label length in characters allowed by HMS.
const MAX_BUTTON_NAME_CHARS: usize = 40;

/// Shared prefix of every HMS request body. `ttl` is inserted immediately after this prefix.
const START: &str = r#"{"validate_only":false,"message":{"android":{"#;

/// Outer wrapper bytes outside the `message` JSON object: `{"validate_only":false,"message":` + `}`.
const OUTER_WRAPPER_LEN: usize = r#"{"validate_only":false,"message":"#.len() + 1;

/// Worst-case length of `"ttl":"1296000s",` inserted into `message.android`.
const MAX_TTL_FIELD_LEN: usize = r#""ttl":"1296000s","#.len();

/// Documented HMS Push Kit v1 business response codes.
const WORDS: &[&str] = &[
    "80000000", "80100000", "80100001", "80100003", "80100004", "80100013", "80100016", "80200001",
    "80200003", "80200005", "80300002", "80300007", "80300008", "80300010", "80300011", "80300013",
    "80600003", "81000001",
];

/// Longer `requestId` values are ignored so provider replies cannot bloat storage.
const MAX_REQUEST_ID_LEN: usize = 255;

pub struct Hms {
    path: PathAndQuery,
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
    target: Target,
}

impl Hms {
    pub fn new(app: &App, config: &HmsConfig) -> Self {
        let path = format!("/v1/{}/messages:send", config.client_id);
        Self {
            path: path.parse().expect("a client ID fits in a path"),
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
            target: Target {
                key: TargetKey {
                    app: app.name.clone(),
                    provider: ProviderKind::Hms,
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

impl Provider for Hms {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Hms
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
        let is_silent = content.is_silent();
        let language = variant.language.as_deref();
        let grouped_body = variant
            .grouped
            .map(|count| self.grouped_text.render(language, count));
        let (body, insert_at, sealed_plain, sealed_len) = if variant.is_sealed && !is_silent {
            let (plain, field_len) =
                crate::sealing::prepare_sealed(content, language, grouped_body.as_deref(), true)?;
            let neutral = self.neutral_text.text(language);
            let (body, insert_at) = build_sealed_body(about, neutral);
            (body, insert_at, plain, field_len)
        } else {
            let (body, insert_at) = build_body(content, about, language, grouped_body.as_deref());
            (body, insert_at, None, 0)
        };
        // `Personal::write` with `is_escaped = true` adds 4 backslashes for `,\"token\":\"...\"`.
        let escaped_token_len = if self.needed.token_len > 0 {
            self.needed.token_len + 4
        } else {
            0
        };
        let size =
            (body.len() - OUTER_WRAPPER_LEN) + MAX_TTL_FIELD_LEN + escaped_token_len + sealed_len;
        check_limit(size, LIMIT)?;
        let content_type = HeaderValue::from_static("application/json; charset=UTF-8");
        Ok(Prepared {
            id: about.id,
            expires_at: about.expires_at,
            body: body.into(),
            insert_at,
            headers: [(CONTENT_TYPE, content_type)].into_iter().collect(),
            size,
            limit: LIMIT,
            sealed_plain,
        })
    }

    fn shared(&self, prepared: &Prepared, now: Millis) -> (HeaderMap, Bytes) {
        let body = with_ttl_and_token(&prepared.body, prepared.expires_at, now, None);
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
        let Address::Hms { token } = address_of(device)? else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        let sealed = crate::sealing::seal_for_device(prepared, personal, device)?;
        let personal = Personal {
            sealed: sealed.as_deref(),
            ..*personal
        };
        let personalized = personal.write(&prepared.body, prepared.insert_at, true);
        let body = with_ttl_and_token(&personalized, prepared.expires_at, now, Some(token));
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
            Some(Address::Hms { token }) => Some(&**token),
            _ => None,
        };
        let parsed = serde_json::from_slice::<HmsResponse<'_>>(&answer.body).ok();
        if let Some(response) = parsed
            && let Some(code) = documented(WORDS, response.code)
        {
            let words = Cow::Borrowed(code);
            let provider_id = request_id(response.request_id);
            return match code {
                "80000000" => Outcome::Accepted { provider_id },
                "80100000" => partial_outcome(response.msg, device_token, provider_id, words),
                // All tokens invalid: Huawei lists wrong app ID / URL / other app among causes, so
                // fail and count toward `many_invalid_addresses` without deleting the device.
                "80300007" => Outcome::invalid(Reason::AddressInvalid, words),
                "80100001" | "80100003" | "80100004" | "80100013" | "80300010" => {
                    Outcome::failed(Reason::RequestRefused, words)
                }
                "80100016" => Outcome::failed(Reason::ContentRefused, words),
                "80300008" => Outcome::failed(Reason::PayloadTooLarge, words),
                "80200003" | "80200005" => Outcome::Refused {
                    reason: Reason::CredentialsRefused,
                    answer: words,
                    needs_new_token: true,
                },
                "80200001" | "80600003" | "80300002" | "80300011" | "80300013" => {
                    Outcome::refused(Reason::CredentialsRefused, words)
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
            Address::Hms { .. } => Ok(self.target.key.clone()),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, _: &TargetKey) -> Target {
        self.target.clone()
    }
}

#[derive(Deserialize)]
struct HmsResponse<'a> {
    code: &'a str,
    #[serde(default)]
    msg: Option<&'a str>,
    #[serde(default, rename = "requestId")]
    request_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct PartialMsg {
    #[serde(default)]
    success: u32,
    #[serde(default)]
    illegal_tokens: Vec<String>,
}

fn partial_outcome(
    msg: Option<&str>,
    device_token: Option<&str>,
    provider_id: Option<Box<str>>,
    words: Cow<'static, str>,
) -> Outcome {
    let parsed = msg.and_then(|raw| serde_json::from_str::<PartialMsg>(raw).ok());
    let Some(partial) = parsed else {
        return Outcome::invalid(Reason::AddressInvalid, words);
    };
    if let Some(token) = device_token
        && partial.illegal_tokens.iter().any(|bad| bad == token)
    {
        return Outcome::gone(words);
    }
    if partial.success > 0 {
        return Outcome::Accepted { provider_id };
    }
    Outcome::invalid(Reason::AddressInvalid, words)
}

fn request_id(id: Option<&str>) -> Option<Box<str>> {
    id.filter(|id| !id.is_empty() && id.len() <= MAX_REQUEST_ID_LEN)
        .map(Into::into)
}

/// Inserts `ttl` into `message.android` and optionally appends `"token":["<token>"]` to `message`.
fn with_ttl_and_token(body: &[u8], expires_at: Millis, now: Millis, token: Option<&str>) -> Bytes {
    let seconds = ((expires_at - now) / 1000).clamp(0, MAX_TTL_SECONDS);
    let ttl = format!(r#""ttl":"{seconds}s","#);
    let suffix = &body[START.len()..body.len() - 2];
    let token_extra = token.map_or(0, |token| token.len() + 16);
    let mut out = Vec::with_capacity(body.len() + ttl.len() + token_extra);
    out.extend_from_slice(START.as_bytes());
    out.extend_from_slice(ttl.as_bytes());
    out.extend_from_slice(suffix);
    if let Some(token) = token {
        out.extend_from_slice(br#","token":["#);
        push_string(&mut out, token);
        out.push(b']');
    }
    out.extend_from_slice(b"}}");
    out.into()
}

/// Builds a data-only HMS request body for a sealed notification so the app's `HmsMessageService`
/// receives `sous_push.sealed` in `message.data` and decrypts it on device.
fn build_sealed_body(about: &About<'_>, neutral_text: &str) -> (Vec<u8>, usize) {
    let mut body = Vec::with_capacity(neutral_text.len() + 260);
    body.extend_from_slice(START.as_bytes());
    push_field(&mut body, "urgency", "NORMAL");
    body.push(b'}');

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
    push_name(&mut body, "data");
    body.push(b'"');
    push_escaped_inner(&mut body, prefix);
    let insert_at = body.len();
    push_escaped_inner(&mut body, suffix);
    body.push(b'"');
    body.extend_from_slice(b"}}");
    (body, insert_at)
}

/// Builds the shared HMS request body (without `ttl` and `token`) and the byte offset inside the
/// escaped `message.data` string where [`Personal::write`] splices `token` and `clear`.
fn build_body(
    content: &Content,
    about: &About<'_>,
    language: Option<&str>,
    grouped_body: Option<&str>,
) -> (Vec<u8>, usize) {
    let extras = content.extras.as_deref();
    let is_silent = extras.is_some_and(|extras| extras.is_silent);
    let mut body = Vec::with_capacity(content.size() + 360);
    body.extend_from_slice(START.as_bytes());

    if is_silent {
        // Silent updates are sent as HMS data messages with NORMAL urgency (HIGH requires a
        // special Huawei permission).
        push_field(&mut body, "urgency", "NORMAL");
        body.push(b'}');
        let insert_at = push_data_string(&mut body, content, about, extras, false, true);
        body.extend_from_slice(b"}}");
        return (body, insert_at);
    }

    let resolved = crate::templates::resolve_texts(content, language);
    push_name(&mut body, "notification");
    body.push(b'{');
    if let Some(grouped) = grouped_body {
        push_field(&mut body, "body", grouped);
    } else {
        if let Some(title) = resolved.title {
            push_field(&mut body, "title", title);
        }
        if let Some(text) = text_with_subtitle_of(resolved.subtitle, resolved.text) {
            push_field(&mut body, "body", &text);
        }
        if let Some(image) = extras.and_then(|extras| extras.image.as_deref()) {
            push_field(&mut body, "image", image);
        }
    }
    push_field(&mut body, "tag", &about.replace_id.text());
    let importance = match about.urgency {
        Urgency::Low => "LOW",
        Urgency::Normal | Urgency::Urgent => "NORMAL",
    };
    push_field(&mut body, "importance", importance);
    if let Some(category) = about.category {
        push_field(&mut body, "channel_id", category);
    }
    if let Some(sound) = extras.and_then(|extras| extras.sound.as_deref()) {
        push_field(&mut body, "sound", sound);
        push_bool(&mut body, "default_sound", false);
    }
    if let Some(actions) = extras
        .map(|extras| extras.actions.as_slice())
        .filter(|actions| !actions.is_empty() && grouped_body.is_none())
    {
        push_name(&mut body, "buttons");
        body.push(b'[');
        for (index, action) in actions.iter().enumerate() {
            if index > 0 {
                body.push(b',');
            }
            body.push(b'{');
            let label = truncate_chars(&action.title, MAX_BUTTON_NAME_CHARS);
            push_field(&mut body, "name", &label);
            push_number(&mut body, "action_type", 0);
            body.push(b'}');
        }
        body.push(b']');
    }
    push_name(&mut body, "click_action");
    body.push(b'{');
    match content
        .link
        .as_deref()
        .filter(|link| link.starts_with("https://"))
    {
        Some(url) => {
            push_number(&mut body, "type", 2);
            push_field(&mut body, "url", url);
        }
        None => {
            push_number(&mut body, "type", 3);
        }
    }
    body.extend_from_slice(b"}}}");

    let insert_at = push_data_string(&mut body, content, about, extras, true, false);
    body.extend_from_slice(b"}}");
    (body, insert_at)
}

/// Appends `"data":"{...}"` as a JSON string containing `sous_push` and `content.data`, returning
/// the byte offset inside the escaped string where [`Personal::write`] splices per-device fields.
fn push_data_string(
    body: &mut Vec<u8>,
    content: &Content,
    about: &About<'_>,
    extras: Option<&crate::message::Extras>,
    include_actions: bool,
    include_silent: bool,
) -> usize {
    let mut data = Vec::with_capacity(content.data.as_ref().map_or(0, |d| d.get().len()) + 160);
    data.push(b'{');
    push_name(&mut data, "sous_push");
    let sous_insert_at = push_sous_push(
        &mut data,
        about.id,
        content.link.as_deref(),
        extras,
        false,
        include_actions,
        include_silent,
    );
    if let Some(fields) = &content.data {
        push_fields(&mut data, fields);
    }
    data.push(b'}');

    let prefix = std::str::from_utf8(&data[..sous_insert_at]).expect("JSON is UTF-8");
    let suffix = std::str::from_utf8(&data[sous_insert_at..]).expect("JSON is UTF-8");
    push_name(body, "data");
    body.push(b'"');
    push_escaped_inner(body, prefix);
    let insert_at = body.len();
    push_escaped_inner(body, suffix);
    body.push(b'"');
    insert_at
}

fn push_escaped_inner(out: &mut Vec<u8>, text: &str) {
    let mut quoted = Vec::with_capacity(text.len() + 16);
    push_string(&mut quoted, text);
    out.extend_from_slice(&quoted[1..quoted.len() - 1]);
}

fn truncate_chars(text: &str, max_chars: usize) -> Cow<'_, str> {
    if text.chars().count() <= max_chars {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.chars().take(max_chars).collect())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kitchen_config::Secret;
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

    fn hms_config() -> HmsConfig {
        HmsConfig {
            client_id: "100200300".into(),
            client_secret: Secret::new("hms-unit-test-secret"),
            max_connections: NonZeroU32::new(8).unwrap(),
            url: "https://push-api.cloud.huawei.com".parse().unwrap(),
            token_url: "https://oauth-login.cloud.huawei.com/oauth2/v3/token"
                .parse()
                .unwrap(),
        }
    }

    fn hms_app() -> App {
        App {
            hms: Some(hms_config()),
            ..App::for_tests(APP)
        }
    }

    fn hms() -> Hms {
        let app = hms_app();
        Hms::new(&app, app.hms.as_ref().unwrap())
    }

    fn device() -> Device {
        Device {
            user: "ann".into(),
            id: "huawei-1".into(),
            platform: Platform::Android,
            address: Some(Address::Hms {
                token: "hms-device-token-1".into(),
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
    fn builds_notification_and_rich_request_matching_preview() {
        let provider = hms();
        let mut msg = content(json!({
            "title": "Order ready",
            "subtitle": "Counter 2",
            "text": "Pickup before 18:00",
            "link": "https://shop.example/orders/42",
            "data": { "order": "42" },
        }));
        msg.extras = Some(Box::new(Extras {
            image: Some("https://cdn.shop.example/order.png".into()),
            sound: Some("chime".into()),
            actions: vec![Action {
                id: "view".into(),
                title: "View order".into(),
                link: Some("https://shop.example/orders/42".into()),
            }],
            ..Extras::default()
        }));
        let about = about();
        let prepared = provider
            .prepare(&msg, &about, Variant::plain(Platform::Android))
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
                "POST /v1/100200300/messages:send",
                "authorization: Bearer fake",
                "content-type: application/json; charset=UTF-8",
            ]
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["validate_only"], false);
        assert_eq!(body["message"]["token"], json!(["hms-device-token-1"]));
        assert_eq!(body["message"]["android"]["ttl"], "3600s");
        let notif = &body["message"]["android"]["notification"];
        assert_eq!(notif["title"], "Order ready");
        assert_eq!(notif["body"], "Counter 2\nPickup before 18:00");
        assert_eq!(notif["image"], "https://cdn.shop.example/order.png");
        assert_eq!(notif["sound"], "chime");
        assert_eq!(notif["default_sound"], false);
        assert_eq!(notif["importance"], "NORMAL");
        assert_eq!(notif["channel_id"], "orders");
        assert_eq!(notif["tag"], about.replace_id.text());
        assert_eq!(
            notif["click_action"],
            json!({ "type": 2, "url": "https://shop.example/orders/42" })
        );
        assert_eq!(
            notif["buttons"],
            json!([{ "name": "View order", "action_type": 0 }])
        );
        let data: Value = serde_json::from_str(body["message"]["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["order"], "42");
        assert_eq!(data["sous_push"]["id"], about.id.to_string());
        assert_eq!(data["sous_push"]["link"], "https://shop.example/orders/42");
        assert_eq!(data["sous_push"]["actions"][0]["id"], "view");

        assert_previewed(&provider, &prepared, CREATED_AT, &request, &request.body);
    }

    #[test]
    fn builds_silent_data_message_and_personal_fields() {
        let mut app = hms_app();
        app.tracking = Some(TrackingConfig {
            key: [9; 32].into(),
        });
        let provider = Hms::new(&app, app.hms.as_ref().unwrap());
        let mut msg = content(json!({ "data": { "sync": "inbox" } }));
        msg.extras = Some(Box::new(Extras {
            is_silent: true,
            ..Extras::default()
        }));
        let about = About {
            urgency: Urgency::Low,
            expires_at: CREATED_AT + 20 * 24 * 60 * 60 * 1000,
            ..about()
        };
        let prepared = provider
            .prepare(&msg, &about, Variant::plain(Platform::Android))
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
        assert_eq!(body["message"]["android"]["ttl"], "1296000s");
        assert_eq!(body["message"]["android"]["urgency"], "NORMAL");
        assert!(body["message"]["android"].get("notification").is_none());
        let data: Value = serde_json::from_str(body["message"]["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["sync"], "inbox");
        assert_eq!(data["sous_push"]["silent"], true);
        assert_eq!(data["sous_push"]["token"], track);
        assert_eq!(data["sous_push"]["clear"], json!([clear[0].text()]));
    }

    #[test]
    fn rejects_live_activities_and_oversized_payloads() {
        let provider = hms();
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
                .prepare(&activity_msg, &about(), Variant::plain(Platform::Android))
                .err()
                .unwrap()
                .reason,
            Reason::NotSupported
        );

        let big = content(json!({ "text": "x".repeat(4000) }));
        let err = provider
            .prepare(&big, &about(), Variant::plain(Platform::Android))
            .err()
            .unwrap();
        assert_eq!(err.reason, Reason::PayloadTooLarge);
        assert_eq!(err.size.unwrap().1, LIMIT);
    }

    #[test]
    fn maps_every_documented_hms_code_and_http_status() {
        let provider = hms();
        let device = device();
        let check = |status, headers: &[(&'static str, &str)], body: &str| {
            provider.outcome(&answer(status, headers, body), &device, None, CREATED_AT)
        };

        assert_eq!(
            check(
                200,
                &[],
                r#"{"code":"80000000","msg":"Success","requestId":"req-42"}"#
            ),
            Outcome::Accepted {
                provider_id: Some("req-42".into()),
            }
        );

        // Partial success with our token in illegal_tokens -> gone.
        let partial_gone = json!({
            "code": "80100000",
            "msg": json!({
                "success": 0,
                "failure": 1,
                "illegal_tokens": ["hms-device-token-1"],
            })
            .to_string(),
            "requestId": "req-1",
        })
        .to_string();
        assert_eq!(
            check(200, &[], &partial_gone),
            Outcome::gone(Cow::Borrowed("80100000"))
        );

        // Partial success where our token succeeded -> accepted.
        let partial_ok = json!({
            "code": "80100000",
            "msg": json!({
                "success": 1,
                "failure": 1,
                "illegal_tokens": ["other-token"],
            })
            .to_string(),
            "requestId": "req-2",
        })
        .to_string();
        assert_eq!(
            check(200, &[], &partial_ok),
            Outcome::Accepted {
                provider_id: Some("req-2".into()),
            }
        );

        // 80300007 -> invalid, counts for alert, NEVER deletes device.
        assert_eq!(
            check(
                200,
                &[],
                r#"{"code":"80300007","msg":"All the tokens are invalid"}"#
            ),
            Outcome::invalid(Reason::AddressInvalid, Cow::Borrowed("80300007"))
        );

        for code in ["80100001", "80100003", "80100004", "80100013", "80300010"] {
            let body = format!(r#"{{"code":"{code}","msg":"bad"}}"#);
            assert_eq!(
                check(200, &[], &body),
                Outcome::failed(Reason::RequestRefused, Cow::Borrowed(code)),
                "{code}"
            );
        }

        assert_eq!(
            check(200, &[], r#"{"code":"80100016","msg":"sensitive"}"#),
            Outcome::failed(Reason::ContentRefused, Cow::Borrowed("80100016"))
        );
        assert_eq!(
            check(200, &[], r#"{"code":"80300008","msg":"too large"}"#),
            Outcome::failed(Reason::PayloadTooLarge, Cow::Borrowed("80300008"))
        );

        for code in ["80200003", "80200005"] {
            let body = format!(r#"{{"code":"{code}","msg":"expired"}}"#);
            assert_eq!(
                check(401, &[], &body),
                Outcome::Refused {
                    reason: Reason::CredentialsRefused,
                    answer: Cow::Borrowed(code),
                    needs_new_token: true,
                },
                "{code}"
            );
        }

        for code in ["80200001", "80600003", "80300002", "80300011", "80300013"] {
            let body = format!(r#"{{"code":"{code}","msg":"denied"}}"#);
            assert_eq!(
                check(403, &[], &body),
                Outcome::refused(Reason::CredentialsRefused, Cow::Borrowed(code)),
                "{code}"
            );
        }

        assert!(matches!(
            check(500, &[], r#"{"code":"81000001","msg":"internal"}"#),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                ..
            }
        ));

        assert_eq!(
            check(401, &[], ""),
            Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer: Cow::Owned("status 401".into()),
                needs_new_token: true,
            }
        );
        assert_eq!(
            check(404, &[], ""),
            Outcome::refused(Reason::CredentialsRefused, Cow::Owned("status 404".into()))
        );
        assert!(matches!(
            check(503, &[("retry-after", "120")], ""),
            Outcome::Later {
                reason: Reason::ProviderThrottled,
                scope: Scope::Target,
                wait,
                ..
            } if wait.at_least == Some(Duration::from_secs(120))
        ));
        assert!(matches!(
            check(502, &[], ""),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                ..
            }
        ));
    }

    #[test]
    fn hides_provider_body_secrets_from_outcomes() {
        let provider = hms();
        let secret = "hunter2";
        let bodies = [
            format!(r#"{{"code":"80300007","msg":"{secret}"}}"#),
            format!(r#"{{"code":"{secret}","msg":"{secret}"}}"#),
            format!(r#"{{"code":"80100000","msg":"{secret}"}}"#),
            secret.to_owned(),
        ];
        assert_hides(&provider, &device(), secret, &bodies);
    }

    #[test]
    fn seals_hms_payload_as_data_message_with_rfc8291() {
        use crate::{
            config::EncryptionConfig,
            crypto::{encryption::testing::device_key, envelope::testing::unseal},
            message::{Keys, decode_key},
        };

        let mut app = hms_app();
        app.encryption = Some(EncryptionConfig {
            neutral_text: std::collections::BTreeMap::from([(
                "en".into(),
                "New encrypted message".into(),
            )]),
            required: true,
        });
        let provider = Hms::new(&app, app.hms.as_ref().unwrap());
        let msg = content(json!({ "title": "Secret", "text": "HMS private payload" }));
        let prepared = provider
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
        let mut dev = device();
        let auth = decode_key(Some(crate::testing::WEB_PUSH_KEYS.1)).unwrap();
        dev.encryption = Some(Box::new(Keys {
            p256dh: decode_key(Some(crate::testing::WEB_PUSH_KEYS.0)).unwrap(),
            auth,
        }));
        let req = provider
            .request(&prepared, &Personal::default(), &dev, &access(), CREATED_AT)
            .unwrap();
        assert!(!String::from_utf8_lossy(&req.body).contains("HMS private payload"));
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let data: Value = serde_json::from_str(body["message"]["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["sous_push"]["neutral"], "New encrypted message");
        let decrypted = unseal(
            data["sous_push"]["sealed"].as_str().unwrap(),
            &device_key(),
            &auth,
        )
        .unwrap();
        let plain: Value = serde_json::from_slice(&decrypted).unwrap();
        assert_eq!(plain["text"], "HMS private payload");
    }
}
