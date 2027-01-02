//! Simulated Huawei HMS Push Kit v1 and OAuth2 client-credentials login service.

use std::{
    collections::{HashMap, HashSet},
    sync::{PoisonError, RwLock},
    time::{Duration, Instant},
};

use http::{
    HeaderMap, Method,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use jiff::Timestamp;
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value, json};

use super::{
    Checked, Shared,
    behaviour::{Answer, Behaviour, hash_of},
    connection::Arrived,
    credentials::{HMS_CLIENT_ID, HMS_CLIENT_SECRET},
};

const MAX_PAYLOAD_BYTES: usize = 4096;
const MAX_TOKENS: usize = 1000;
const MAX_TTL_SECONDS: u64 = 1_296_000;
const MAX_BUTTONS: usize = 3;
const MAX_BUTTON_NAME_CHARS: usize = 40;

const MESSAGE_FIELDS: [&str; 6] = [
    "data",
    "notification",
    "android",
    "token",
    "topic",
    "condition",
];
const ANDROID_FIELDS: [&str; 9] = [
    "collapse_key",
    "urgency",
    "category",
    "ttl",
    "bi_tag",
    "fast_app_target",
    "data",
    "notification",
    "target_user_type",
];
const NOTIFICATION_FIELDS: [&str; 17] = [
    "title",
    "body",
    "click_action",
    "notify_id",
    "tag",
    "image",
    "buttons",
    "importance",
    "badge",
    "channel_id",
    "sound",
    "default_sound",
    "foreground_show",
    "visibility",
    "icon",
    "color",
    "when",
];

#[derive(Default)]
pub struct Hms {
    tokens: RwLock<HashMap<String, Instant>>,
    expired: RwLock<HashSet<String>>,
}

enum TokenCheck {
    Valid,
    Expired,
    Invalid,
}

impl Hms {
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
        token.push_str("hmstoken-");
        token.extend(std::iter::repeat_with(fastrand::alphanumeric).take(48));
        let end = Instant::now() + Duration::from_secs(seconds.into());
        let mut tokens = self.tokens.write().unwrap_or_else(PoisonError::into_inner);
        tokens.insert(token.clone(), end);
        token
    }
}

/// Checks a push request to Huawei HMS v1 (`POST /v1/{client_id}/messages:send`).
pub(super) fn check(shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    if let Err(answer) = check_message(shared, request, &mut checked) {
        checked.refused = Some(answer);
    }
    checked
}

/// Checks an OAuth2 client-credentials login request (`POST /oauth2/v3/token`).
pub(super) fn log_in(_shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    if let Err((error, sub_error, description)) = check_login(request) {
        checked.notes.push(format!(
            "hms login failed ({error}/{sub_error}): {description}"
        ));
        checked.refused = Some(Answer::new(400).json(&json!({
            "error": error,
            "sub_error": sub_error,
            "error_description": description,
        })));
    }
    checked
}

pub(super) fn logged_in(shared: &Shared, behaviour: &Behaviour) -> Answer {
    let seconds = behaviour.access_token_seconds;
    Answer::new(200).json(&json!({
        "access_token": shared.hms.new_token(seconds),
        "expires_in": seconds,
        "token_type": "Bearer",
    }))
}

pub(super) fn accepted(device: &str) -> Answer {
    hms_answer(200, "80000000", "Success", device)
}

pub(super) fn gone(device: &str) -> Answer {
    let msg = json!({
        "success": 0,
        "failure": 1,
        "illegal_tokens": [device],
    })
    .to_string();
    hms_answer(200, "80100000", &msg, device)
}

pub(super) fn hms_answer(status: u16, code: &str, msg: &str, seed: &str) -> Answer {
    let now = Timestamp::now().as_microsecond();
    let request_id = format!("{now}{:08x}", hash_of((seed, now)) as u32);
    Answer::new(status).json(&json!({
        "code": code,
        "msg": msg,
        "requestId": request_id,
    }))
}

fn check_login(request: &Arrived) -> Result<(), (u32, u32, &'static str)> {
    if request.method != Method::POST || request.path != "/oauth2/v3/token" {
        return Err((1101, 20002, "unknown method or path"));
    }
    if !is_type(&request.headers, "application/x-www-form-urlencoded") {
        return Err((1101, 20002, "content-type must be form-urlencoded"));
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
        return Err((1101, 20002, "unsupported grant_type"));
    }
    let client_id = field("client_id").unwrap_or_default();
    if client_id != HMS_CLIENT_ID {
        return Err((1101, 20003, "invalid client_id"));
    }
    let client_secret = field("client_secret").unwrap_or_default();
    if client_secret.is_empty() {
        return Err((1101, 20171, "empty client_secret"));
    }
    if client_secret != HMS_CLIENT_SECRET {
        return Err((1101, 12304, "invalid client_secret"));
    }
    Ok(())
}

fn check_message(shared: &Shared, request: &Arrived, checked: &mut Checked) -> Result<(), Answer> {
    let refuse = |checked: &mut Checked, note: &str, answer: Answer| {
        checked.notes.push(note.to_owned());
        answer
    };
    match shared.hms.verify(&request.headers) {
        TokenCheck::Valid => {}
        TokenCheck::Expired => {
            let answer = hms_answer(401, "80200003", "OAuth Token Expired", "");
            return Err(refuse(checked, "expired HMS access token", answer));
        }
        TokenCheck::Invalid => {
            let answer = hms_answer(401, "80200001", "OAuth authentication error", "");
            return Err(refuse(checked, "no valid HMS access token", answer));
        }
    }
    let client_id = request
        .path
        .strip_prefix("/v1/")
        .and_then(|rest| rest.strip_suffix("/messages:send"))
        .filter(|_| request.method == Method::POST);
    let Some(client_id) = client_id else {
        return Err(refuse(
            checked,
            "unknown HMS method or path",
            Answer::new(404),
        ));
    };
    if client_id != HMS_CLIENT_ID {
        let answer = hms_answer(
            403,
            "80300002",
            "No permission to send message to this app",
            "",
        );
        return Err(refuse(checked, "wrong HMS client_id", answer));
    }
    if !is_type(&request.headers, "application/json") {
        checked
            .notes
            .push("HMS request missing JSON content-type".to_owned());
    }
    let content: Value = serde_json::from_slice(&request.body).map_err(|_| {
        refuse(
            checked,
            "invalid HMS JSON body",
            hms_answer(400, "80100003", "Illegal message structure", ""),
        )
    })?;
    checked.content = content;
    let mut notes = Vec::new();
    let result = check_content(&checked.content, &mut checked.device, &mut notes);
    checked.notes.append(&mut notes);
    result.inspect_err(|answer| {
        checked.notes.push(format!("hms answered {}", answer.body));
    })
}

fn check_content(
    content: &Value,
    device: &mut String,
    notes: &mut Vec<String>,
) -> Result<(), Answer> {
    let Some(root) = content.as_object() else {
        return Err(hms_answer(400, "80100003", "Body must be JSON object", ""));
    };
    check_fields(root, &["validate_only", "message"], "root")?;
    let Some(message) = root.get("message").and_then(Value::as_object) else {
        return Err(hms_answer(400, "80100001", "message is required", ""));
    };
    check_fields(message, &MESSAGE_FIELDS, "message")?;
    let Some(tokens) = message.get("token").and_then(Value::as_array) else {
        return Err(hms_answer(
            400,
            "80100001",
            "message.token must be array",
            "",
        ));
    };
    if tokens.is_empty() {
        return Err(hms_answer(400, "80100001", "message.token is empty", ""));
    }
    if tokens.len() > MAX_TOKENS {
        return Err(hms_answer(400, "80300010", "Too many tokens", ""));
    }
    for token in tokens {
        if token.as_str().is_none_or(str::is_empty) {
            return Err(hms_answer(
                400,
                "80100001",
                "empty token in message.token",
                "",
            ));
        }
    }
    device.clone_from(&tokens[0].as_str().unwrap_or_default().to_owned());

    // Payload size limit: 4096 bytes for `message` without `token`.
    let mut without_tokens = message.clone();
    without_tokens.remove("token");
    let body_bytes = Value::Object(without_tokens).to_string().len();
    if body_bytes > MAX_PAYLOAD_BYTES {
        return Err(hms_answer(
            400,
            "80300008",
            "Message body size exceeds 4096 bytes",
            device,
        ));
    }

    if let Some(data) = message.get("data")
        && !data.is_string()
    {
        return Err(hms_answer(
            400,
            "80100001",
            "message.data must be a string",
            device,
        ));
    }

    let mut has_notification = message.contains_key("notification");
    if let Some(android) = message.get("android") {
        let Some(android) = android.as_object() else {
            return Err(hms_answer(
                400,
                "80100003",
                "message.android must be an object",
                device,
            ));
        };
        check_fields(android, &ANDROID_FIELDS, "message.android")?;
        if let Some(ttl) = android.get("ttl")
            && !is_ttl(ttl)
        {
            return Err(hms_answer(400, "80100004", "invalid ttl", device));
        }
        if let Some(collapse) = android.get("collapse_key")
            && !collapse
                .as_i64()
                .is_some_and(|value| (-1..=100).contains(&value))
        {
            return Err(hms_answer(400, "80100013", "invalid collapse_key", device));
        }
        if let Some(urgency) = android.get("urgency")
            && !matches!(urgency.as_str(), Some("HIGH" | "NORMAL"))
        {
            return Err(hms_answer(400, "80100001", "invalid urgency", device));
        }
        if let Some(notification) = android.get("notification") {
            has_notification = true;
            check_notification(notification, device, notes)?;
        }
    }

    if !has_notification && !message.contains_key("data") {
        return Err(hms_answer(
            400,
            "80100001",
            "message needs data or notification",
            device,
        ));
    }
    Ok(())
}

fn check_notification(
    notification: &Value,
    device: &str,
    notes: &mut Vec<String>,
) -> Result<(), Answer> {
    let Some(notification) = notification.as_object() else {
        return Err(hms_answer(
            400,
            "80100003",
            "android.notification must be an object",
            device,
        ));
    };
    check_fields(notification, &NOTIFICATION_FIELDS, "android.notification")?;
    let Some(click) = notification.get("click_action").and_then(Value::as_object) else {
        return Err(hms_answer(
            400,
            "80100001",
            "click_action is required",
            device,
        ));
    };
    match click.get("type").and_then(Value::as_u64) {
        Some(1) => {
            if !click.contains_key("intent") && !click.contains_key("action") {
                return Err(hms_answer(
                    400,
                    "80100001",
                    "click_action type 1 requires intent or action",
                    device,
                ));
            }
        }
        Some(2) => {
            if !click
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|url| url.starts_with("https://"))
            {
                return Err(hms_answer(
                    400,
                    "80100001",
                    "click_action type 2 requires https url",
                    device,
                ));
            }
        }
        Some(3) => {}
        _ => {
            return Err(hms_answer(
                400,
                "80100001",
                "invalid click_action.type",
                device,
            ));
        }
    }
    if let Some(importance) = notification.get("importance")
        && !matches!(importance.as_str(), Some("LOW" | "NORMAL"))
    {
        return Err(hms_answer(400, "80100001", "invalid importance", device));
    }
    if let Some(image) = notification.get("image")
        && !image
            .as_str()
            .is_some_and(|url| url.starts_with("https://"))
    {
        notes.push("hms notification.image is not an https URL".to_owned());
    }
    if let Some(buttons) = notification.get("buttons") {
        let Some(buttons) = buttons.as_array() else {
            return Err(hms_answer(400, "80100001", "buttons must be array", device));
        };
        if buttons.len() > MAX_BUTTONS {
            return Err(hms_answer(400, "80100001", "at most 3 buttons", device));
        }
        for button in buttons {
            let Some(button) = button.as_object() else {
                return Err(hms_answer(400, "80100001", "button must be object", device));
            };
            let valid_name = button
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| {
                    !name.is_empty() && name.chars().count() <= MAX_BUTTON_NAME_CHARS
                });
            let valid_type = button
                .get("action_type")
                .and_then(Value::as_u64)
                .is_some_and(|kind| kind <= 4);
            if !valid_name || !valid_type {
                return Err(hms_answer(400, "80100001", "invalid button", device));
            }
        }
    }
    Ok(())
}

fn check_fields(fields: &Map<String, Value>, known: &[&str], parent: &str) -> Result<(), Answer> {
    if let Some(name) = fields.keys().find(|name| !known.contains(&name.as_str())) {
        return Err(hms_answer(
            400,
            "80100001",
            &format!("unknown field {name} in {parent}"),
            "",
        ));
    }
    Ok(())
}

fn is_ttl(ttl: &Value) -> bool {
    ttl.as_str()
        .and_then(|value| value.strip_suffix('s'))
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .is_some_and(|seconds| seconds <= MAX_TTL_SECONDS)
}

fn is_type(headers: &HeaderMap, wanted: &str) -> bool {
    headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(wanted.as_bytes()))
}
