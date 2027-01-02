//! Windows Push Notification Services (WNS) provider (Microsoft Entra ID, toast XML and raw).

use std::{borrow::Cow, time::Duration};

use base64::Engine as _;
use bytes::Bytes;
use http::{
    HeaderMap, HeaderName, HeaderValue, Uri,
    header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
    uri::{Authority, PathAndQuery},
};

use crate::{
    config::{App, WnsConfig},
    message::{Address, Content, Device, MAX_LIFE, Origin},
    model::{AppName, Millis, ProviderKind, Urgency},
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

use super::{
    About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
    Provider, Scope, TargetKey, Variant, address_of, authority, check_limit,
    json::{push_field, push_fields, push_name, push_string},
    push_sous_push, retry_after, status_words,
};

/// Maximum encoded payload size accepted by WNS for toast and raw notifications.
const LIMIT: usize = 5000;

/// Maximum toast action buttons supported by Windows toast schema.
const MAX_ACTIONS: usize = 5;

/// WNS channels expire after 30 days. A `410` on a younger channel keeps the device.
const CHANNEL_EXPIRY_MS: Millis = 30 * 24 * 60 * 60 * 1000;

/// Longer `X-WNS-Msg-ID` values are ignored so provider replies cannot bloat storage.
const MAX_MSG_ID_LEN: usize = 255;

/// Extra bytes needed when 4 `"` characters of `,"token":"..."` become `&quot;` inside `launch`.
const XML_TOKEN_QUOTE_OVERHEAD: usize = 4 * ("&quot;".len() - 1);

const X_WNS_TYPE: HeaderName = HeaderName::from_static("x-wns-type");
const X_WNS_TTL: HeaderName = HeaderName::from_static("x-wns-ttl");
const X_WNS_CACHE_POLICY: HeaderName = HeaderName::from_static("x-wns-cache-policy");
const X_WNS_PRIORITY: HeaderName = HeaderName::from_static("x-wns-priority");

/// Checks whether a canonical `Origin` (`https://<host>[:<port>]`) is a valid WNS host on the
/// default HTTPS port: `notify.windows.com` or `*.notify.windows.com` (case-insensitive).
pub fn is_wns_origin(origin: &str) -> bool {
    let Some(host) = origin.strip_prefix("https://") else {
        return false;
    };
    if host.contains(':') || host.starts_with('.') || host.contains("..") {
        return false;
    }
    host.eq_ignore_ascii_case("notify.windows.com")
        || host.to_ascii_lowercase().ends_with(".notify.windows.com")
}

pub struct Wns {
    app: AppName,
    max_connections: usize,
    override_authority: Option<Authority>,
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
}

impl Wns {
    pub fn new(app: &App, config: &WnsConfig) -> Self {
        Self {
            app: app.name.clone(),
            max_connections: config.max_connections.get() as usize,
            override_authority: config.url.as_ref().map(authority),
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
        }
    }
}

impl Provider for Wns {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Wns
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
        let priority = match about.urgency {
            Urgency::Urgent => "1",
            Urgency::Normal => "2",
            Urgency::Low => "3",
        };
        let mut headers = HeaderMap::with_capacity(6);
        headers.insert(X_WNS_PRIORITY, HeaderValue::from_static(priority));

        let (body, insert_at, size) = if variant.is_sealed && !is_silent {
            let language = variant.language.as_deref();
            let neutral = self.neutral_text.text(language);
            let (_, sealed_len) = crate::sealing::prepare_sealed(content, language, None, false)?;
            let (body, insert_at) = build_sealed_raw(about, neutral);
            let size = body.len() + self.needed.token_len + sealed_len;
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            headers.insert(X_WNS_TYPE, HeaderValue::from_static("wns/raw"));
            headers.insert(X_WNS_CACHE_POLICY, HeaderValue::from_static("cache"));
            (body, insert_at, size)
        } else if is_silent {
            let (body, insert_at) = build_raw(content, about, extras);
            let size = body.len() + self.needed.token_len;
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            headers.insert(X_WNS_TYPE, HeaderValue::from_static("wns/raw"));
            headers.insert(X_WNS_CACHE_POLICY, HeaderValue::from_static("cache"));
            (body, insert_at, size)
        } else {
            let language = variant.language.as_deref();
            let grouped_body = variant
                .grouped
                .map(|count| self.grouped_text.render(language, count));
            let (body, insert_at) =
                build_toast(content, about, language, grouped_body.as_deref(), extras);
            let token_overhead = if self.needed.token_len > 0 {
                self.needed.token_len + XML_TOKEN_QUOTE_OVERHEAD
            } else {
                0
            };
            let size = body.len() + token_overhead;
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/xml"));
            headers.insert(X_WNS_TYPE, HeaderValue::from_static("wns/toast"));
            (body, insert_at, size)
        };

        check_limit(size, LIMIT)?;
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
        // WNS does not document TTL=0; clamp to at least 1 second so expiring messages expire.
        let seconds =
            ((prepared.expires_at - now) / 1000).clamp(1, MAX_LIFE.as_secs().cast_signed());
        headers.insert(X_WNS_TTL, seconds.into());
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
        let Address::Wns { channel, origin } = address_of(device)? else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        // Check channel host again before sending so the Entra token can never go to another host.
        if !is_wns_origin(&origin.0) {
            return Err(Reason::AddressInvalid.into());
        }
        let path = channel_path(channel, origin).ok_or(Reason::AddressInvalid)?;
        let is_raw = prepared
            .headers
            .get(&X_WNS_TYPE)
            .is_some_and(|value| value == "wns/raw");
        let body = if is_raw {
            personal.write(&prepared.body, prepared.insert_at, false)
        } else {
            write_xml_personal(&prepared.body, prepared.insert_at, personal)
        };
        check_limit(body.len(), LIMIT)?;
        let (mut headers, _) = self.shared(prepared, now);
        headers.insert(CONTENT_LENGTH, body.len().into());
        headers.insert(AUTHORIZATION, access.authorization.clone());
        Ok(PushRequest {
            path,
            headers,
            body,
        })
    }

    fn outcome(&self, answer: &Answer, device: &Device, _: Option<Millis>, now: Millis) -> Outcome {
        let status_word = wns_status(&answer.headers);
        let later = |first, reason, scope, words| {
            let wait = Backoff::doubling(Duration::from_secs(first)).as_asked(answer, now);
            Outcome::later(wait, reason, scope, words)
        };

        match answer.status.as_u16() {
            200 => match status_word {
                Some("dropped") => {
                    Outcome::failed(Reason::DroppedByProvider, Cow::Borrowed("dropped"))
                }
                Some("channelthrottled") => later(
                    60,
                    Reason::DeviceThrottled,
                    Scope::Device,
                    Cow::Borrowed("channelthrottled"),
                ),
                _ => Outcome::Accepted {
                    provider_id: msg_id(&answer.headers),
                },
            },
            400 | 405 => Outcome::failed(Reason::RequestRefused, status_words(answer)),
            401 => Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer: status_words(answer),
                needs_new_token: true,
            },
            403 => Outcome::refused(Reason::CredentialsRefused, status_words(answer)),
            404 => Outcome::gone(status_words(answer)),
            406 | 429 => later(
                60,
                Reason::ProviderThrottled,
                Scope::Target,
                status_words(answer),
            ),
            410 => {
                if is_domain_blocked(&answer.headers) {
                    return Outcome::refused(
                        Reason::DomainBlocked,
                        Cow::Borrowed("Domain Blocked"),
                    );
                }
                // WNS 410 means either channel expired (30 days) or domain blocked. Remove the
                // device only when the registration age confirms expiry; otherwise keep it and
                // count toward `many_invalid_addresses`.
                if now.saturating_sub(device.registered_at) >= CHANNEL_EXPIRY_MS {
                    Outcome::gone(status_words(answer))
                } else {
                    Outcome::invalid(Reason::AddressInvalid, status_words(answer))
                }
            }
            413 => match status_word {
                Some("channelthrottled") => later(
                    60,
                    Reason::DeviceThrottled,
                    Scope::Device,
                    Cow::Borrowed("channelthrottled"),
                ),
                _ if retry_after(&answer.headers, now).is_some() => later(
                    60,
                    Reason::ProviderThrottled,
                    Scope::Target,
                    status_words(answer),
                ),
                _ => Outcome::failed(Reason::PayloadTooLarge, status_words(answer)),
            },
            300..400 => Outcome::failed(Reason::EndpointRedirected, status_words(answer)),
            500.. => Outcome::unavailable(answer, status_words(answer), now),
            _ => Outcome::failed(Reason::UnexpectedAnswer, status_words(answer)),
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        match address_of(device)? {
            Address::Wns { origin, .. }
                if !is_wns_origin(&origin.0) || origin.authority().is_none() =>
            {
                Err(Reason::AddressInvalid.into())
            }
            Address::Wns { origin, .. } => Ok(TargetKey {
                app: self.app.clone(),
                provider: ProviderKind::Wns,
                scope: origin.0.clone(),
            }),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, key: &TargetKey) -> Target {
        let (authority, is_from_device) = match &self.override_authority {
            Some(override_auth) => (override_auth.clone(), false),
            None => (
                Origin(key.scope.clone())
                    .authority()
                    .expect("`target` refuses invalid origins"),
                true,
            ),
        };
        Target {
            key: key.clone(),
            authority,
            alpn: Alpn::Http1,
            is_from_device,
            is_known_server: false,
            limits: ConnectionLimits {
                max_connections: self.max_connections,
                starts_with_one: false,
            },
        }
    }
}

/// Extracts the exact path and query from a WNS channel URI without altering percent-encoding,
/// verifying that the URI still targets `origin` over HTTPS.
fn channel_path(channel: &str, origin: &Origin) -> Option<PathAndQuery> {
    if channel.contains('#') {
        return None;
    }
    let parsed_origin = Origin::of(channel)?;
    if parsed_origin != *origin {
        return None;
    }
    let uri: Uri = channel.parse().ok()?;
    if uri.scheme_str() != Some("https") {
        return None;
    }
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    uri.into_parts()
        .path_and_query
        .or_else(|| Some(PathAndQuery::from_static("/")))
}

/// Reads `X-WNS-Status` or `X-WNS-NotificationStatus` (documented on the raw page).
fn wns_status(headers: &HeaderMap) -> Option<&'static str> {
    let raw = headers
        .get("x-wns-status")
        .or_else(|| headers.get("x-wns-notificationstatus"))?
        .as_bytes()
        .trim_ascii();
    ["received", "dropped", "channelthrottled"]
        .into_iter()
        .find(|word| raw.eq_ignore_ascii_case(word.as_bytes()))
}

fn is_domain_blocked(headers: &HeaderMap) -> bool {
    headers
        .get("x-wns-error-description")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|text| text.to_ascii_lowercase().contains("domain blocked"))
}

fn msg_id(headers: &HeaderMap) -> Option<Box<str>> {
    headers
        .get("x-wns-msg-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= MAX_MSG_ID_LEN)
        .map(Into::into)
}

/// Builds `wns/raw` JSON for backend-sealed passthrough notifications.
fn build_sealed_raw(about: &About<'_>, neutral_text: &str) -> (Vec<u8>, usize) {
    let mut body = Vec::with_capacity(neutral_text.len() + 160);
    body.extend_from_slice(br#"{"sous_push":{"#);
    push_field(&mut body, "id", &about.id.to_string());
    push_field(&mut body, "replace_id", &about.replace_id.text());
    if let Some(category) = about.category {
        push_field(&mut body, "category", category);
    }
    push_field(&mut body, "neutral", neutral_text);
    let insert_at = body.len();
    body.extend_from_slice(b"}}");
    (body, insert_at)
}

/// Builds the JSON payload for `X-WNS-Type: wns/raw` (silent notifications).
fn build_raw(
    content: &Content,
    about: &About<'_>,
    extras: Option<&crate::message::Extras>,
) -> (Vec<u8>, usize) {
    let mut body = Vec::with_capacity(content.size() + 160);
    body.push(b'{');
    push_name(&mut body, "sous_push");
    let insert_at = push_sous_push(
        &mut body,
        about.id,
        content.link.as_deref(),
        extras,
        false,
        false,
        true,
    );
    if let Some(fields) = &content.data {
        push_fields(&mut body, fields);
    }
    body.push(b'}');
    (body, insert_at)
}

/// Builds strictly XML-escaped Windows Toast XML for `X-WNS-Type: wns/toast`. Returns `(xml,
/// insert_at)` where `insert_at` is inside the XML-escaped `launch` attribute right before the
/// closing `}` of `sous_push`.
fn build_toast(
    content: &Content,
    about: &About<'_>,
    language: Option<&str>,
    grouped_body: Option<&str>,
    extras: Option<&crate::message::Extras>,
) -> (Vec<u8>, usize) {
    let mut launch = Vec::with_capacity(content.data.as_ref().map_or(0, |d| d.get().len()) + 160);
    launch.push(b'{');
    push_name(&mut launch, "sous_push");
    let launch_insert = push_sous_push(
        &mut launch,
        about.id,
        content.link.as_deref(),
        extras,
        false,
        false,
        false,
    );
    if let Some(fields) = &content.data {
        push_fields(&mut launch, fields);
    }
    launch.push(b'}');
    let launch_prefix = std::str::from_utf8(&launch[..launch_insert]).expect("JSON is UTF-8");
    let launch_suffix = std::str::from_utf8(&launch[launch_insert..]).expect("JSON is UTF-8");

    let mut xml = Vec::with_capacity(content.size() + launch.len() + 320);
    xml.extend_from_slice(br#"<toast launch=""#);
    push_xml_escaped(&mut xml, launch_prefix);
    let insert_at = xml.len();
    push_xml_escaped(&mut xml, launch_suffix);
    xml.push(b'"');
    if about.urgency == Urgency::Urgent {
        xml.extend_from_slice(br#" scenario="urgent""#);
    }
    xml.push(b'>');

    if let Some(category) = about.category {
        xml.extend_from_slice(br#"<header id=""#);
        push_xml_escaped(&mut xml, category);
        xml.extend_from_slice(br#"" title=""#);
        push_xml_escaped(&mut xml, category);
        xml.extend_from_slice(br#"" arguments=""#);
        push_xml_escaped(&mut xml, category);
        xml.extend_from_slice(br#""/>"#);
    }

    xml.extend_from_slice(br#"<visual><binding template="ToastGeneric">"#);
    let resolved = crate::templates::resolve_texts(content, language);
    let mut wrote_text = false;
    if let Some(grouped) = grouped_body {
        if let Some(title) = resolved.title.filter(|text| !text.is_empty()) {
            push_text_element(&mut xml, title);
        }
        push_text_element(&mut xml, grouped);
        wrote_text = true;
    } else {
        for part in [resolved.title, resolved.subtitle, resolved.text]
            .into_iter()
            .flatten()
            .filter(|text| !text.is_empty())
        {
            push_text_element(&mut xml, part);
            wrote_text = true;
        }
    }
    if !wrote_text {
        push_text_element(&mut xml, " ");
    }
    if grouped_body.is_none()
        && let Some(image) = extras.and_then(|extras| extras.image.as_deref())
    {
        xml.extend_from_slice(br#"<image src=""#);
        push_xml_escaped(&mut xml, image);
        xml.extend_from_slice(br#""/>"#);
    }
    xml.extend_from_slice(b"</binding></visual>");

    if grouped_body.is_none()
        && let Some(actions) = extras
            .map(|extras| extras.actions.as_slice())
            .filter(|actions| !actions.is_empty())
    {
        xml.extend_from_slice(b"<actions>");
        for action in actions.iter().take(MAX_ACTIONS) {
            let (activation, arguments) = match action
                .link
                .as_deref()
                .filter(|link| link.starts_with("https://") || link.starts_with("http://"))
            {
                Some(url) => ("protocol", url),
                None => ("foreground", &*action.id),
            };
            xml.extend_from_slice(br#"<action content=""#);
            push_xml_escaped(&mut xml, &action.title);
            xml.extend_from_slice(br#"" arguments=""#);
            push_xml_escaped(&mut xml, arguments);
            xml.extend_from_slice(br#"" activationType=""#);
            xml.extend_from_slice(activation.as_bytes());
            xml.extend_from_slice(br#""/>"#);
        }
        xml.extend_from_slice(b"</actions>");
    }

    match extras.and_then(|extras| extras.sound.as_deref()) {
        Some(sound)
            if sound.eq_ignore_ascii_case("none") || sound.eq_ignore_ascii_case("silent") =>
        {
            xml.extend_from_slice(br#"<audio silent="true"/>"#);
        }
        Some(sound) => {
            xml.extend_from_slice(br#"<audio src=""#);
            push_xml_escaped(&mut xml, sound);
            xml.extend_from_slice(br#""/>"#);
        }
        None if about.urgency == Urgency::Low => {
            xml.extend_from_slice(br#"<audio silent="true"/>"#);
        }
        None => {}
    }

    xml.extend_from_slice(b"</toast>");
    (xml, insert_at)
}

fn push_text_element(xml: &mut Vec<u8>, text: &str) {
    xml.extend_from_slice(b"<text>");
    push_xml_escaped(xml, text);
    xml.extend_from_slice(b"</text>");
}

/// Escapes all five XML 1.0 special characters (`&`, `<`, `>`, `"`, `'`) and strips illegal XML
/// control characters so both element text and attribute values are always well-formed XML 1.0.
fn push_xml_escaped(out: &mut Vec<u8>, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.extend_from_slice(b"&amp;"),
            '<' => out.extend_from_slice(b"&lt;"),
            '>' => out.extend_from_slice(b"&gt;"),
            '"' => out.extend_from_slice(b"&quot;"),
            '\'' => out.extend_from_slice(b"&apos;"),
            // XML 1.0 forbids C0 controls other than TAB, LF, CR.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
}

/// Splices per-device `token` and `clear` fields inside the XML-escaped `launch` attribute.
fn write_xml_personal(body: &Bytes, insert_at: usize, personal: &Personal<'_>) -> Bytes {
    if personal.is_empty() {
        return body.clone();
    }
    let mut json_fragment = Vec::with_capacity(96);
    if let Some(track) = personal.track {
        json_fragment.extend_from_slice(br#","token":"#);
        push_string(&mut json_fragment, track);
    }
    if !personal.clears.is_empty() {
        json_fragment.extend_from_slice(br#","clear":["#);
        for (index, id) in personal.clears.iter().enumerate() {
            if index > 0 {
                json_fragment.push(b',');
            }
            json_fragment.push(b'"');
            let mut buf = [0u8; 22];
            let len = base64::prelude::BASE64_URL_SAFE_NO_PAD
                .encode_slice(id.0, &mut buf)
                .expect("16 bytes encode to 22 base64url bytes");
            json_fragment.extend_from_slice(&buf[..len]);
            json_fragment.push(b'"');
        }
        json_fragment.push(b']');
    }
    let fragment = std::str::from_utf8(&json_fragment).expect("JSON is UTF-8");
    let mut out = Vec::with_capacity(body.len() + fragment.len() + 48);
    out.extend_from_slice(&body[..insert_at]);
    push_xml_escaped(&mut out, fragment);
    out.extend_from_slice(&body[insert_at..]);
    out.into()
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
        providers::testing::{CREATED_AT, about, access, answer, assert_hides, content, head_of},
        testing::APP,
    };

    const CHANNEL: &str = "https://wns2-by3p.notify.windows.com/?token=AwYAAABa5cJ3%2Btest%3D%3D";

    fn wns_config(url: Option<&str>) -> WnsConfig {
        WnsConfig {
            tenant_id: "00000000-0000-0000-0000-000000000001".into(),
            client_id: "00000000-0000-0000-0000-000000000002".into(),
            client_secret: Secret::new("wns-unit-test-secret"),
            max_connections: NonZeroU32::new(8).unwrap(),
            url: url.map(|u| u.parse().unwrap()),
            token_url: "https://login.microsoftonline.com/00000000-0000-0000-0000-000000000001/oauth2/v2.0/token"
                .parse()
                .unwrap(),
        }
    }

    fn wns_app(url: Option<&str>) -> App {
        App {
            wns: Some(wns_config(url)),
            ..App::for_tests(APP)
        }
    }

    fn provider() -> Wns {
        let app = wns_app(None);
        Wns::new(&app, app.wns.as_ref().unwrap())
    }

    fn device_registered_at(registered_at: Millis) -> Device {
        Device {
            user: "ann".into(),
            id: "win-desktop-1".into(),
            platform: Platform::Windows,
            address: Some(Address::Wns {
                channel: CHANNEL.into(),
                origin: Origin::of(CHANNEL).unwrap(),
            }),
            removed: None,
            language: None,
            time_zone: None,
            registered_at,
            encryption: None,
            is_confirmed: true,
        }
    }

    fn device() -> Device {
        device_registered_at(CREATED_AT)
    }

    #[test]
    fn validates_wns_origins_strictly() {
        for good in [
            "https://notify.windows.com",
            "https://wns2-by3p.notify.windows.com",
            "https://WNS2-PAR02P.NOTIFY.WINDOWS.COM",
            "https://a.b.notify.windows.com",
        ] {
            assert!(is_wns_origin(good), "{good}");
        }
        for bad in [
            "http://wns2-by3p.notify.windows.com",
            "https://wns2-by3p.notify.windows.com:8443",
            "https://.notify.windows.com",
            "https://a..notify.windows.com",
            "https://evil-notify.windows.com",
            "https://notify.windows.com.evil.example",
            "https://127.0.0.1",
            "https://127.0.0.1:8443",
            "https://localhost",
        ] {
            assert!(!is_wns_origin(bad), "{bad}");
        }
    }

    #[test]
    fn builds_escaped_toast_xml_and_preserves_channel_query_encoding() {
        let provider = provider();
        let mut msg = content(json!({
            "title": "A < B & \"C\" 'D'",
            "subtitle": "Sub > title",
            "text": "Order #42 & ready",
            "link": "https://shop.example/orders?a=1&b=2",
            "data": { "note": "<xml>&\"quoted\"" },
        }));
        msg.extras = Some(Box::new(Extras {
            image: Some("https://cdn.shop.example/img.png?w=100&h=100".into()),
            sound: Some("ms-winsoundevent:Notification.Reminder".into()),
            actions: vec![
                Action {
                    id: "open".into(),
                    title: "Open & View".into(),
                    link: Some("https://shop.example/o?x=1&y=2".into()),
                },
                Action {
                    id: "ack<1>".into(),
                    title: "Ack 'now'".into(),
                    link: None,
                },
            ],
            ..Extras::default()
        }));
        let about = about();
        let prepared = provider
            .prepare(&msg, &about, Variant::plain(Platform::Windows))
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
                "POST /?token=AwYAAABa5cJ3%2Btest%3D%3D",
                "authorization: Bearer fake",
                &expected_len,
                "content-type: text/xml",
                "x-wns-priority: 1",
                "x-wns-ttl: 3600",
                "x-wns-type: wns/toast",
            ]
        );
        // Must never emit Windows Phone / tile headers.
        for forbidden in [
            "x-wns-tag",
            "x-wns-group",
            "x-wns-suppresspopup",
            "x-wns-match",
            "x-wns-cache-policy",
        ] {
            assert!(request.headers.get(forbidden).is_none(), "{forbidden}");
        }

        let xml = std::str::from_utf8(&request.body).unwrap();
        assert!(xml.starts_with(r#"<toast launch=""#), "{xml}");
        assert!(xml.contains(r#"scenario="urgent""#), "{xml}");
        assert!(
            xml.contains(r#"<header id="orders" title="orders" arguments="orders"/>"#),
            "{xml}"
        );
        assert!(
            xml.contains(
                "<text>A &lt; B &amp; &quot;C&quot; &apos;D&apos;</text>\
                 <text>Sub &gt; title</text>\
                 <text>Order #42 &amp; ready</text>"
            ),
            "{xml}"
        );
        assert!(
            xml.contains(r#"<image src="https://cdn.shop.example/img.png?w=100&amp;h=100"/>"#),
            "{xml}"
        );
        assert!(
            xml.contains(
                r#"<action content="Open &amp; View" arguments="https://shop.example/o?x=1&amp;y=2" activationType="protocol"/>"#
            ),
            "{xml}"
        );
        assert!(
            xml.contains(
                r#"<action content="Ack &apos;now&apos;" arguments="ack&lt;1&gt;" activationType="foreground"/>"#
            ),
            "{xml}"
        );
        assert!(
            xml.contains(r#"<audio src="ms-winsoundevent:Notification.Reminder"/>"#),
            "{xml}"
        );
        assert!(xml.ends_with("</toast>"), "{xml}");

        // Preview headers and body match the request (without authorization/content-length).
        let (shared_headers, shared_body) = provider.shared(&prepared, CREATED_AT);
        assert_eq!(shared_body, request.body);
        assert_eq!(shared_headers.get("x-wns-type").unwrap(), "wns/toast");
        assert_eq!(shared_headers.get("x-wns-ttl").unwrap(), "3600");
        assert!(shared_headers.get("authorization").is_none());
    }

    #[test]
    fn splices_personal_fields_safely_in_toast_and_builds_raw_notifications() {
        let mut app = wns_app(None);
        app.tracking = Some(TrackingConfig {
            key: [4; 32].into(),
        });
        let provider = Wns::new(&app, app.wns.as_ref().unwrap());
        let clear = [ReplaceId::of(&APP.into(), "old-1")];
        let track = "t".repeat(crate::tracking::TOKEN_LEN);
        let personal = Personal {
            track: Some(&track),
            clears: &clear,
            activity_token: None,
            sealed: None,
        };

        // Toast personal splice keeps XML attribute quotes properly escaped.
        let toast_msg = content(json!({ "title": "Hello" }));
        let prepared = provider
            .prepare(&toast_msg, &about(), Variant::plain(Platform::Windows))
            .unwrap();
        let request = provider
            .request(&prepared, &personal, &device(), &access(), CREATED_AT)
            .unwrap();
        let xml = std::str::from_utf8(&request.body).unwrap();
        let launch_start = xml.find(r#"launch=""#).unwrap() + r#"launch=""#.len();
        let launch_end = xml[launch_start..].find('"').unwrap() + launch_start;
        let launch_escaped = &xml[launch_start..launch_end];
        let launch_unescaped = launch_escaped
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        let launch_json: Value = serde_json::from_str(&launch_unescaped).unwrap();
        assert_eq!(launch_json["sous_push"]["token"], track);
        assert_eq!(launch_json["sous_push"]["clear"], json!([clear[0].text()]));

        // Silent -> raw notification with application/octet-stream and X-WNS-Cache-Policy: cache.
        let mut raw_msg = content(json!({ "data": { "sync": "inbox" } }));
        raw_msg.extras = Some(Box::new(Extras {
            is_silent: true,
            ..Extras::default()
        }));
        let low_about = About {
            urgency: Urgency::Low,
            ..about()
        };
        let prepared = provider
            .prepare(&raw_msg, &low_about, Variant::plain(Platform::Windows))
            .unwrap();
        let request = provider
            .request(&prepared, &personal, &device(), &access(), CREATED_AT)
            .unwrap();
        let expected_len = format!("content-length: {}", request.body.len());
        assert_eq!(
            head_of(&request),
            [
                "POST /?token=AwYAAABa5cJ3%2Btest%3D%3D",
                "authorization: Bearer fake",
                &expected_len,
                "content-type: application/octet-stream",
                "x-wns-cache-policy: cache",
                "x-wns-priority: 3",
                "x-wns-ttl: 3600",
                "x-wns-type: wns/raw",
            ]
        );
        let raw_json: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(raw_json["sync"], "inbox");
        assert_eq!(raw_json["sous_push"]["silent"], true);
        assert_eq!(raw_json["sous_push"]["token"], track);
        assert_eq!(raw_json["sous_push"]["clear"], json!([clear[0].text()]));
    }

    #[test]
    fn rejects_foreign_channel_hosts_live_activities_and_oversized_payloads() {
        let provider = provider();
        let bad_device = Device {
            address: Some(Address::Wns {
                channel: "https://evil.example/?token=abc".into(),
                origin: Origin("https://evil.example".into()),
            }),
            ..device()
        };
        assert_eq!(
            provider.target(&bad_device).unwrap_err(),
            Reason::AddressInvalid.into()
        );
        let prepared = provider
            .prepare(
                &content(json!({ "title": "Hi" })),
                &about(),
                Variant::plain(Platform::Windows),
            )
            .unwrap();
        assert_eq!(
            provider
                .request(
                    &prepared,
                    &Personal::default(),
                    &bad_device,
                    &access(),
                    CREATED_AT
                )
                .err()
                .unwrap(),
            Reason::AddressInvalid.into()
        );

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
                .prepare(&activity_msg, &about(), Variant::plain(Platform::Windows))
                .err()
                .unwrap()
                .reason,
            Reason::NotSupported
        );

        let big = content(json!({ "text": "x".repeat(5000) }));
        let err = provider
            .prepare(&big, &about(), Variant::plain(Platform::Windows))
            .err()
            .unwrap();
        assert_eq!(err.reason, Reason::PayloadTooLarge);
        assert_eq!(err.size.unwrap().1, LIMIT);
    }

    #[test]
    fn maps_every_documented_wns_status_410_age_rule_and_both_413_meanings() {
        let provider = provider();
        let young = device_registered_at(CREATED_AT - 5 * 24 * 60 * 60 * 1000);
        let old = device_registered_at(CREATED_AT - 30 * 24 * 60 * 60 * 1000);
        let check = |dev: &Device, status, headers: &[(&'static str, &str)]| {
            provider.outcome(&answer(status, headers, ""), dev, None, CREATED_AT)
        };

        assert_eq!(
            check(
                &young,
                200,
                &[("x-wns-status", "received"), ("x-wns-msg-id", "wns-msg-42")]
            ),
            Outcome::Accepted {
                provider_id: Some("wns-msg-42".into()),
            }
        );
        assert_eq!(
            check(&young, 200, &[("x-wns-status", "dropped")]),
            Outcome::failed(Reason::DroppedByProvider, Cow::Borrowed("dropped"))
        );
        assert_eq!(
            check(&young, 200, &[("x-wns-notificationstatus", "dropped")]),
            Outcome::failed(Reason::DroppedByProvider, Cow::Borrowed("dropped"))
        );
        assert!(matches!(
            check(&young, 200, &[("x-wns-status", "channelthrottled")]),
            Outcome::Later {
                reason: Reason::DeviceThrottled,
                scope: Scope::Device,
                answer: Some(Cow::Borrowed("channelthrottled")),
                ..
            }
        ));

        assert_eq!(
            check(&young, 400, &[]),
            Outcome::failed(Reason::RequestRefused, Cow::Owned("status 400".into()))
        );
        assert_eq!(
            check(&young, 401, &[]),
            Outcome::Refused {
                reason: Reason::CredentialsRefused,
                answer: Cow::Owned("status 401".into()),
                needs_new_token: true,
            }
        );
        assert_eq!(
            check(&young, 403, &[]),
            Outcome::refused(Reason::CredentialsRefused, Cow::Owned("status 403".into()))
        );
        assert_eq!(
            check(&young, 404, &[]),
            Outcome::gone(Cow::Owned("status 404".into()))
        );
        assert!(matches!(
            check(&young, 406, &[("retry-after", "120")]),
            Outcome::Later {
                reason: Reason::ProviderThrottled,
                scope: Scope::Target,
                wait,
                ..
            } if wait.at_least == Some(Duration::from_secs(120))
        ));

        // 410 on a young channel (< 30 days) keeps the device and counts toward alerts.
        assert_eq!(
            check(&young, 410, &[]),
            Outcome::invalid(Reason::AddressInvalid, Cow::Owned("status 410".into()))
        );
        // 410 on an old channel (>= 30 days) confirms expiry and removes the device.
        assert_eq!(
            check(&old, 410, &[]),
            Outcome::gone(Cow::Owned("status 410".into()))
        );
        // 410 with Domain Blocked pauses target regardless of age and keeps the device.
        assert_eq!(
            check(
                &old,
                410,
                &[("x-wns-error-description", "Domain Blocked by WNS")]
            ),
            Outcome::refused(Reason::DomainBlocked, Cow::Borrowed("Domain Blocked"))
        );

        // Both meanings of HTTP 413: payload too large vs throttled.
        assert_eq!(
            check(&young, 413, &[]),
            Outcome::failed(Reason::PayloadTooLarge, Cow::Owned("status 413".into()))
        );
        assert!(matches!(
            check(&young, 413, &[("x-wns-status", "channelthrottled")]),
            Outcome::Later {
                reason: Reason::DeviceThrottled,
                scope: Scope::Device,
                ..
            }
        ));
        assert!(matches!(
            check(&young, 413, &[("retry-after", "60")]),
            Outcome::Later {
                reason: Reason::ProviderThrottled,
                scope: Scope::Target,
                wait,
                ..
            } if wait.at_least == Some(Duration::from_secs(60))
        ));

        assert!(matches!(
            check(&young, 503, &[("retry-after", "30")]),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                scope: Scope::Target,
                wait,
                ..
            } if wait.at_least == Some(Duration::from_secs(30))
        ));
        assert!(matches!(
            check(&young, 500, &[]),
            Outcome::Later {
                reason: Reason::ProviderUnavailable,
                scope: Scope::Delivery,
                ..
            }
        ));
        assert_eq!(
            check(&young, 302, &[]),
            Outcome::failed(Reason::EndpointRedirected, Cow::Owned("status 302".into()))
        );
    }

    #[test]
    fn hides_wns_error_description_and_body_secrets_from_outcomes() {
        let provider = provider();
        let secret = "hunter2";
        assert_hides(&provider, &device(), secret, &[secret.to_owned()]);
    }
}
