//! Simulated Windows Push Notification Services (WNS) and Microsoft Entra ID OAuth2 login.

use std::{
    collections::{HashMap, HashSet},
    sync::{PoisonError, RwLock},
    time::{Duration, Instant},
};

use http::{
    HeaderMap, Method,
    header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
};
use jiff::Timestamp;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use super::{
    Checked, Shared,
    behaviour::{Answer, Behaviour, hash_of},
    connection::Arrived,
    credentials::{WNS_CLIENT_ID, WNS_CLIENT_SECRET, WNS_TENANT_ID},
};

const MAX_PAYLOAD_BYTES: usize = 5000;
const WNS_SCOPE: &str = "https://wns.windows.com/.default";

/// Headers that are tiles-only or Windows Phone only and must never be sent to desktop WNS.
const FORBIDDEN_HEADERS: [&str; 4] = [
    "x-wns-tag",
    "x-wns-group",
    "x-wns-suppresspopup",
    "x-wns-match",
];

#[derive(Default)]
pub struct Wns {
    tokens: RwLock<HashMap<String, Instant>>,
    expired: RwLock<HashSet<String>>,
}

enum TokenCheck {
    Valid,
    Expired,
    Invalid,
}

impl Wns {
    fn verify(&self, headers: &HeaderMap) -> TokenCheck {
        let value = headers.get(AUTHORIZATION);
        let Some(token) = value.and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "))
        else {
            return TokenCheck::Invalid;
        };
        let tokens = self.tokens.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(&end) = tokens.get(token) {
            return if Instant::now() < end {
                TokenCheck::Valid
            } else {
                TokenCheck::Expired
            };
        }
        drop(tokens);
        let expired = self.expired.read().unwrap_or_else(PoisonError::into_inner);
        if expired.contains(token) {
            TokenCheck::Expired
        } else {
            TokenCheck::Invalid
        }
    }

    pub(super) fn forget_tokens(&self) {
        let mut tokens = self.tokens.write().unwrap_or_else(PoisonError::into_inner);
        let mut expired = self.expired.write().unwrap_or_else(PoisonError::into_inner);
        for token in tokens.keys() {
            expired.insert(token.clone());
        }
        tokens.clear();
    }

    fn new_token(&self, seconds: u32) -> String {
        let mut token = String::with_capacity(64);
        token.push_str("wnstoken-");
        token.extend(std::iter::repeat_with(fastrand::alphanumeric).take(48));
        let end = Instant::now() + Duration::from_secs(seconds.into());
        let mut tokens = self.tokens.write().unwrap_or_else(PoisonError::into_inner);
        tokens.insert(token.clone(), end);
        token
    }
}

/// Checks a push request to WNS (`POST /?token=...`).
pub(super) fn check(shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    if let Err(answer) = check_message(shared, request, &mut checked) {
        checked.refused = Some(answer);
    }
    checked
}

/// Checks a Microsoft Entra ID OAuth2 token request (`POST /{tenant}/oauth2/v2.0/token`).
pub(super) fn log_in(_shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    if let Err((status, error, description)) = check_login(request) {
        checked
            .notes
            .push(format!("wns login failed ({error}): {description}"));
        checked.refused = Some(Answer::new(status).json(&json!({
            "error": error,
            "error_description": description,
        })));
    }
    checked
}

pub(super) fn logged_in(shared: &Shared, behaviour: &Behaviour) -> Answer {
    let seconds = behaviour.access_token_seconds;
    // WNS documentation shows `expires_in` as a string; emit a string here so parsing of both
    // forms is exercised end-to-end.
    Answer::new(200).json(&json!({
        "token_type": "Bearer",
        "expires_in": seconds.to_string(),
        "access_token": shared.wns.new_token(seconds),
    }))
}

pub(super) fn accepted(device: &str) -> Answer {
    let now = Timestamp::now().as_microsecond();
    let msg_id = format!("{:016X}", hash_of((device, now)));
    Answer::new(200)
        .header("x-wns-status", "received")
        .header("x-wns-notificationstatus", "received")
        .header("x-wns-msg-id", msg_id)
}

pub(super) fn gone() -> Answer {
    Answer::new(404)
        .header("x-wns-status", "dropped")
        .header("x-wns-error-description", "Channel URI not found")
}

fn check_login(request: &Arrived) -> Result<(), (u16, &'static str, &'static str)> {
    if request.method != Method::POST {
        return Err((405, "invalid_request", "Method must be POST"));
    }
    let expected_path = format!("/{WNS_TENANT_ID}/oauth2/v2.0/token");
    if request.path != expected_path {
        return Err((
            400,
            "invalid_request",
            "AADSTS90002: Tenant not found in directory",
        ));
    }
    if !is_type(&request.headers, "application/x-www-form-urlencoded") {
        return Err((
            400,
            "invalid_request",
            "Content-Type must be application/x-www-form-urlencoded",
        ));
    }
    let form = std::str::from_utf8(&request.body).unwrap_or_default();
    let field = |name: &str| {
        let mut fields = form.split('&').filter_map(|field| field.split_once('='));
        let (_, value) = fields.find(|(known, _)| *known == name)?;
        percent_decode_str(value)
            .decode_utf8()
            .ok()
            .map(|value| value.into_owned())
    };
    if field("grant_type").as_deref() != Some("client_credentials") {
        return Err((400, "unsupported_grant_type", "unsupported grant_type"));
    }
    if field("client_id").as_deref() != Some(WNS_CLIENT_ID) {
        return Err((
            400,
            "unauthorized_client",
            "AADSTS700016: Application was not found in the directory",
        ));
    }
    if field("client_secret").as_deref() != Some(WNS_CLIENT_SECRET) {
        return Err((
            401,
            "invalid_client",
            "AADSTS7000215: Invalid client secret provided",
        ));
    }
    if field("scope").as_deref() != Some(WNS_SCOPE) {
        return Err((400, "invalid_scope", "Invalid WNS OAuth scope"));
    }
    Ok(())
}

fn check_message(shared: &Shared, request: &Arrived, checked: &mut Checked) -> Result<(), Answer> {
    let refuse = |checked: &mut Checked, note: &str, answer: Answer| {
        checked.notes.push(note.to_owned());
        answer
    };
    if request.method != Method::POST {
        return Err(refuse(
            checked,
            "WNS request must use POST",
            Answer::new(405),
        ));
    }
    match shared.wns.verify(&request.headers) {
        TokenCheck::Valid => {}
        TokenCheck::Expired => {
            return Err(refuse(
                checked,
                "expired WNS access token",
                Answer::new(401).header("x-wns-error-description", "Token expired"),
            ));
        }
        TokenCheck::Invalid => {
            return Err(refuse(
                checked,
                "no valid WNS access token",
                Answer::new(401).header("x-wns-error-description", "Invalid token"),
            ));
        }
    }
    let Some(token) = channel_token(&request.path) else {
        return Err(refuse(
            checked,
            "WNS channel path missing token query parameter",
            Answer::new(404).header("x-wns-status", "dropped"),
        ));
    };
    checked.device = token;

    if !request.headers.contains_key(CONTENT_LENGTH) {
        return Err(refuse(
            checked,
            "WNS request missing Content-Length",
            Answer::new(411),
        ));
    }
    if request.body.is_empty() {
        return Err(refuse(
            checked,
            "WNS request body must not be empty",
            Answer::new(400),
        ));
    }
    if request.body.len() > MAX_PAYLOAD_BYTES {
        return Err(refuse(
            checked,
            "WNS request body exceeds 5000 bytes",
            Answer::new(413),
        ));
    }

    for header in FORBIDDEN_HEADERS {
        if request.headers.contains_key(header) {
            return Err(refuse(
                checked,
                &format!("WNS desktop request must not send {header}"),
                Answer::new(400),
            ));
        }
    }

    if let Some(ttl) = request.headers.get("x-wns-ttl") {
        let valid_ttl = ttl
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|seconds| seconds >= 1);
        if !valid_ttl {
            return Err(refuse(
                checked,
                "WNS X-WNS-TTL must be a positive integer",
                Answer::new(400),
            ));
        }
    }

    if let Some(priority) = request.headers.get("x-wns-priority") {
        let valid = priority
            .to_str()
            .ok()
            .is_some_and(|value| matches!(value, "1" | "2" | "3" | "4"));
        if !valid {
            return Err(refuse(
                checked,
                "WNS X-WNS-PRIORITY must be 1..4",
                Answer::new(400),
            ));
        }
    }

    let wns_type = request
        .headers
        .get("x-wns-type")
        .and_then(|value| value.to_str().ok());
    match wns_type {
        Some("wns/toast") => {
            if !is_type(&request.headers, "text/xml") {
                return Err(refuse(
                    checked,
                    "WNS toast requires Content-Type: text/xml",
                    Answer::new(400),
                ));
            }
            if request.headers.contains_key("x-wns-cache-policy") {
                return Err(refuse(
                    checked,
                    "WNS toast must not send X-WNS-Cache-Policy",
                    Answer::new(400),
                ));
            }
            let xml = std::str::from_utf8(&request.body)
                .map_err(|_| refuse(checked, "WNS toast XML is not UTF-8", Answer::new(400)))?;
            let launch = validate_toast_xml(xml).map_err(|problem| {
                refuse(
                    checked,
                    &format!("invalid WNS toast XML: {problem}"),
                    Answer::new(400),
                )
            })?;
            checked.content = launch.unwrap_or_else(|| json!({ "xml": xml }));
        }
        Some("wns/raw") => {
            if !is_type(&request.headers, "application/octet-stream") {
                return Err(refuse(
                    checked,
                    "WNS raw requires Content-Type: application/octet-stream",
                    Answer::new(400),
                ));
            }
            if let Some(policy) = request.headers.get("x-wns-cache-policy")
                && !matches!(policy.to_str().ok(), Some("cache" | "no-cache"))
            {
                return Err(refuse(
                    checked,
                    "invalid X-WNS-Cache-Policy",
                    Answer::new(400),
                ));
            }
            checked.content = serde_json::from_slice(&request.body)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&request.body).into()));
        }
        _ => {
            return Err(refuse(
                checked,
                "WNS request missing or unsupported X-WNS-Type",
                Answer::new(400),
            ));
        }
    }
    Ok(())
}

/// Extracts the `token` query parameter value from `/?token=...` without altering encoding.
fn channel_token(path: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=')
            && key == "token"
            && !value.is_empty()
        {
            return Some(value.to_owned());
        }
    }
    None
}

/// Minimal strict XML 1.0 well-formedness checker for WNS `<toast>` documents. Verifies balanced
/// tags, valid XML entity references (no bare `&`, `<`, `>` in text or bare `"`, `<`, `&` in
/// attribute values), `<toast>` root, `<visual><binding template="ToastGeneric">`, and extracts
/// the parsed `launch` JSON when present.
fn validate_toast_xml(xml: &str) -> Result<Option<Value>, &'static str> {
    if xml
        .bytes()
        .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
    {
        return Err("illegal control character");
    }
    let bytes = xml.as_bytes();
    let mut index = 0;
    let mut stack: Vec<String> = Vec::new();
    let mut seen_root = false;
    let mut seen_toast_binding = false;
    let mut launch_json = None;

    while index < bytes.len() {
        if bytes[index] == b'<' {
            let close = xml[index + 1..]
                .find('>')
                .map(|off| index + 1 + off)
                .ok_or("unterminated tag")?;
            let inside = &xml[index + 1..close];
            if inside.is_empty() {
                return Err("empty tag");
            }
            if let Some(closing) = inside.strip_prefix('/') {
                let expected = stack.pop().ok_or("unexpected closing tag")?;
                if closing != expected {
                    return Err("mismatched closing tag");
                }
            } else {
                let (self_closing, body) = match inside.strip_suffix('/') {
                    Some(rest) => (true, rest),
                    None => (false, inside),
                };
                let name_end = body
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(body.len());
                let name = &body[..name_end];
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err("invalid tag name");
                }
                if !seen_root {
                    if name != "toast" {
                        return Err("root element must be toast");
                    }
                    seen_root = true;
                } else if stack.is_empty() {
                    return Err("multiple root elements");
                }
                let attrs = parse_attributes(&body[name_end..])?;
                if name == "toast"
                    && let Some(launch) = attrs.get("launch")
                    && let Ok(parsed) = serde_json::from_str::<Value>(launch)
                {
                    launch_json = Some(parsed);
                }
                if name == "binding"
                    && attrs.get("template").map(String::as_str) == Some("ToastGeneric")
                {
                    seen_toast_binding = true;
                }
                if !self_closing {
                    stack.push(name.to_owned());
                }
            }
            index = close + 1;
        } else {
            if stack.is_empty() {
                if !bytes[index].is_ascii_whitespace() {
                    return Err("text outside root element");
                }
                index += 1;
                continue;
            }
            let next_tag = xml[index..]
                .find('<')
                .map(|off| index + off)
                .unwrap_or(bytes.len());
            let text = &xml[index..next_tag];
            if text.contains('>') {
                return Err("unescaped '>' in text");
            }
            unescape_xml(text)?;
            index = next_tag;
        }
    }

    if !seen_root || !stack.is_empty() {
        return Err("unclosed tag");
    }
    if !seen_toast_binding {
        return Err("missing ToastGeneric binding");
    }
    Ok(launch_json)
}

fn parse_attributes(mut input: &str) -> Result<HashMap<String, String>, &'static str> {
    let mut attrs = HashMap::new();
    loop {
        input = input.trim_start();
        if input.is_empty() {
            return Ok(attrs);
        }
        let eq = input.find('=').ok_or("attribute missing '='")?;
        let name = input[..eq].trim_end();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err("invalid attribute name");
        }
        let rest = input[eq + 1..].trim_start();
        let after_quote = rest
            .strip_prefix('"')
            .ok_or("attribute must use double quotes")?;
        let end = after_quote
            .find('"')
            .ok_or("unterminated attribute value")?;
        let raw_value = &after_quote[..end];
        if raw_value.contains('<') {
            return Err("unescaped '<' in attribute value");
        }
        let value = unescape_xml(raw_value)?;
        if attrs.insert(name.to_owned(), value).is_some() {
            return Err("duplicate attribute");
        }
        input = &after_quote[end + 1..];
    }
}

fn unescape_xml(text: &str) -> Result<String, &'static str> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';').ok_or("unescaped '&'")?;
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => return Err("unknown XML entity"),
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn is_type(headers: &HeaderMap, wanted: &str) -> bool {
    headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(wanted.as_bytes()))
}
