//! Simulated Huawei HarmonyOS 5+ (HarmonyOS Next) Push Kit v3 service and receipt signer.

use aws_lc_rs::hmac;
use base64::{Engine, prelude::BASE64_STANDARD};
use http::{
    HeaderMap, Method,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use jiff::Timestamp;
use serde_json::{Map, Value, json};

use super::{
    Checked, Shared,
    behaviour::{Answer, hash_of},
    connection::Arrived,
    credentials::{HARMONYOS_KEY_ID, HARMONYOS_PROJECT_ID, HARMONYOS_SUB_ACCOUNT},
    jwt::Jwt,
};

const MAX_PAYLOAD_BYTES: usize = 4096;
const MAX_TOKENS: usize = 1000;
const MAX_TTL_SECONDS: u64 = 1_296_000;
const MAX_JWT_LIFETIME_SECONDS: i64 = 86_400;
const HARMONYOS_AUD: &str = "https://oauth-login.cloud.huawei.com/oauth2/v3/token";

const CATEGORIES: [&str; 13] = [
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

const NOTIFICATION_FIELDS: [&str; 11] = [
    "category",
    "title",
    "body",
    "clickAction",
    "notifyId",
    "appMessageId",
    "image",
    "badge",
    "sound",
    "soundDuration",
    "foregroundShow",
];

const PUSH_OPTIONS_FIELDS: [&str; 5] = ["ttl", "collapseKey", "testMessage", "biTag", "receiptId"];

/// Cached verification result for a HarmonyOS PS256 JWT.
#[derive(Clone)]
pub(super) struct Signed {
    pub issued_at: i64,
    pub expires_at: i64,
}

/// Checks a push request to HarmonyOS Push Kit v3 (`POST /v3/{project_id}/messages:send`).
pub(super) fn check(shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    if let Err(answer) = check_message(shared, request, &mut checked) {
        checked.refused = Some(answer);
    }
    checked
}

pub(super) fn accepted(device: &str) -> Answer {
    harmony_answer(200, "80000000", "Success", device)
}

pub(super) fn gone(device: &str) -> Answer {
    let msg = json!({
        "illegalTokens": { "tokenFormatError": [device] },
        "success": 0,
        "failure": 1,
    })
    .to_string();
    harmony_answer(200, "80100000", &msg, device)
}

pub fn harmony_answer(status: u16, code: &str, msg: &str, seed: &str) -> Answer {
    let now = Timestamp::now().as_microsecond();
    let request_id = format!("{now}{:08x}", hash_of((seed, now)) as u32);
    Answer::new(status).json(&json!({
        "code": code,
        "msg": msg,
        "requestId": request_id,
    }))
}

/// Builds a signed `X-HUAWEI-CALLBACK-ID` header value for simulated delivery receipt tests.
/// Decodes `key` from Base64 when valid, matching Huawei's newer receipt keys.
pub fn receipt_signature(key: &str, user: &str, timestamp_ms: i64, nonce: &str) -> String {
    let key_bytes = BASE64_STANDARD
        .decode(key)
        .ok()
        .filter(|bytes| !bytes.is_empty())
        .unwrap_or_else(|| key.as_bytes().to_vec());
    let message = format!("{timestamp_ms}{nonce}{user}");
    let tag = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, &key_bytes),
        message.as_bytes(),
    );
    let value = BASE64_STANDARD.encode(tag.as_ref());
    format!("timestamp={timestamp_ms}; nonce={nonce}; value={value}")
}

/// Builds a HarmonyOS V2 delivery receipt JSON payload for `(token, result_code, timestamp_ms)`.
pub fn receipt_body(entries: &[(&str, i32, i64)]) -> Value {
    let statuses: Vec<Value> = entries
        .iter()
        .enumerate()
        .map(|(index, &(token, result, timestamp))| {
            json!({
                "biTag": "",
                "pushType": 0,
                "appPackageName": "com.example.shop",
                "token": token,
                "requestId": format!("sim-req-{index}"),
                "deliveryStatus": {
                    "result": result,
                    "timestamp": timestamp,
                }
            })
        })
        .collect();
    json!({ "statuses": statuses })
}

fn check_message(shared: &Shared, request: &Arrived, checked: &mut Checked) -> Result<(), Answer> {
    let refuse = |checked: &mut Checked, note: &str, answer: Answer| {
        checked.notes.push(note.to_owned());
        answer
    };
    verify_jwt(shared, &request.headers).map_err(|(note, answer)| refuse(checked, note, answer))?;

    let project_id = request
        .path
        .strip_prefix("/v3/")
        .and_then(|rest| rest.strip_suffix("/messages:send"))
        .filter(|_| request.method == Method::POST);
    let Some(project_id) = project_id else {
        return Err(refuse(
            checked,
            "unknown HarmonyOS method or path",
            Answer::new(404),
        ));
    };
    if project_id != HARMONYOS_PROJECT_ID {
        let answer = harmony_answer(403, "80300002", "No permission for project", "");
        return Err(refuse(checked, "wrong HarmonyOS project_id", answer));
    }
    let push_type = request
        .headers
        .get("push-type")
        .and_then(|value| value.to_str().ok());
    let Some(push_type) = push_type.filter(|kind| matches!(*kind, "0" | "6")) else {
        let answer = harmony_answer(400, "80100001", "push-type header must be 0 or 6", "");
        return Err(refuse(checked, "missing or unsupported push-type", answer));
    };
    if !is_type(&request.headers, "application/json") {
        checked
            .notes
            .push("HarmonyOS request missing JSON content-type".to_owned());
    }

    let content: Value = serde_json::from_slice(&request.body).map_err(|_| {
        refuse(
            checked,
            "invalid HarmonyOS JSON body",
            harmony_answer(400, "80100003", "Illegal message structure", ""),
        )
    })?;
    checked.content = content;
    let mut notes = Vec::new();
    let result = check_content(push_type, &checked.content, &mut checked.device, &mut notes);
    checked.notes.append(&mut notes);
    result.inspect_err(|answer| {
        checked
            .notes
            .push(format!("harmonyos answered {}", answer.body));
    })
}

fn verify_jwt(shared: &Shared, headers: &HeaderMap) -> Result<(), (&'static str, Answer)> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "));
    let Some(token) = token else {
        return Err((
            "missing HarmonyOS bearer JWT",
            harmony_answer(401, "80200001", "Authentication error", ""),
        ));
    };
    let signed = shared.harmonyos_tokens.get(token, || {
        let jwt = Jwt::read(token)?;
        if !jwt.is_ps256(shared.credentials.harmonyos_key.public_key_raw()) {
            return None;
        }
        if jwt.header["typ"] != "JWT" || jwt.header["kid"] != HARMONYOS_KEY_ID {
            return None;
        }
        if jwt.claims["iss"] != HARMONYOS_SUB_ACCOUNT || jwt.claims["aud"] != HARMONYOS_AUD {
            return None;
        }
        Some(Signed {
            issued_at: jwt.time("iat")?,
            expires_at: jwt.time("exp")?,
        })
    });
    let Some(signed) = signed else {
        return Err((
            "invalid HarmonyOS PS256 JWT",
            harmony_answer(401, "80200001", "Authentication error", ""),
        ));
    };
    if signed.expires_at - signed.issued_at > MAX_JWT_LIFETIME_SECONDS {
        return Err((
            "HarmonyOS JWT valid for more than one day",
            harmony_answer(400, "80300036", "JWT expiration exceeds 24 hours", ""),
        ));
    }
    let now = Timestamp::now().as_second();
    if signed.issued_at - 300 > now || now >= signed.expires_at {
        return Err((
            "expired HarmonyOS JWT",
            harmony_answer(401, "80200005", "JWT expired", ""),
        ));
    }
    Ok(())
}

fn check_content(
    push_type: &str,
    content: &Value,
    device: &mut String,
    notes: &mut Vec<String>,
) -> Result<(), Answer> {
    let Some(root) = content.as_object() else {
        return Err(harmony_answer(
            400,
            "80100003",
            "Body must be JSON object",
            "",
        ));
    };
    check_fields(root, &["payload", "target", "pushOptions"], "root")?;

    let Some(target) = root.get("target").and_then(Value::as_object) else {
        return Err(harmony_answer(400, "80100001", "target is required", ""));
    };
    let Some(tokens) = target.get("token").and_then(Value::as_array) else {
        return Err(harmony_answer(
            400,
            "80100001",
            "target.token must be array",
            "",
        ));
    };
    if tokens.is_empty() {
        return Err(harmony_answer(400, "80100001", "target.token is empty", ""));
    }
    if tokens.len() > MAX_TOKENS {
        return Err(harmony_answer(400, "80300010", "Too many tokens", ""));
    }
    for token in tokens {
        if token.as_str().is_none_or(str::is_empty) {
            return Err(harmony_answer(
                400,
                "80100001",
                "empty token in target.token",
                "",
            ));
        }
    }
    device.clone_from(&tokens[0].as_str().unwrap_or_default().to_owned());

    // Payload limit: 4096 bytes without `target`.
    let mut without_target = root.clone();
    without_target.remove("target");
    if Value::Object(without_target).to_string().len() > MAX_PAYLOAD_BYTES {
        return Err(harmony_answer(
            400,
            "80300008",
            "Message body exceeds 4096 bytes",
            device,
        ));
    }

    if let Some(options) = root.get("pushOptions") {
        let Some(options) = options.as_object() else {
            return Err(harmony_answer(
                400,
                "80100003",
                "pushOptions must be an object",
                device,
            ));
        };
        check_fields(options, &PUSH_OPTIONS_FIELDS, "pushOptions")?;
        if let Some(ttl) = options.get("ttl")
            && ttl.as_u64().is_none_or(|seconds| seconds > MAX_TTL_SECONDS)
        {
            return Err(harmony_answer(
                400,
                "80100001",
                "pushOptions.ttl must be integer 0..=1296000",
                device,
            ));
        }
        if let Some(collapse) = options.get("collapseKey")
            && !collapse
                .as_i64()
                .is_some_and(|value| (-1..=100).contains(&value))
        {
            return Err(harmony_answer(
                400,
                "80100001",
                "invalid pushOptions.collapseKey",
                device,
            ));
        }
    }

    let Some(payload) = root.get("payload").and_then(Value::as_object) else {
        return Err(harmony_answer(
            400,
            "80100001",
            "payload is required",
            device,
        ));
    };

    match push_type {
        "0" => check_notification_payload(payload, device, notes),
        "6" => check_background_payload(payload, device),
        _ => Err(harmony_answer(
            400,
            "80100001",
            "unsupported push-type",
            device,
        )),
    }
}

fn check_notification_payload(
    payload: &Map<String, Value>,
    device: &str,
    notes: &mut Vec<String>,
) -> Result<(), Answer> {
    check_fields(payload, &["notification"], "payload")?;
    let Some(notification) = payload.get("notification").and_then(Value::as_object) else {
        return Err(harmony_answer(
            400,
            "80100001",
            "payload.notification is required for push-type 0",
            device,
        ));
    };
    check_fields(notification, &NOTIFICATION_FIELDS, "payload.notification")?;

    let category = notification.get("category").and_then(Value::as_str);
    if !category.is_some_and(|cat| CATEGORIES.contains(&cat)) {
        return Err(harmony_answer(
            400,
            "80100001",
            "notification.category is required and must be documented",
            device,
        ));
    }
    if notification
        .get("title")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(harmony_answer(
            400,
            "80100001",
            "notification.title is required",
            device,
        ));
    }
    if notification
        .get("body")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(harmony_answer(
            400,
            "80100001",
            "notification.body is required",
            device,
        ));
    }
    let Some(click) = notification.get("clickAction").and_then(Value::as_object) else {
        return Err(harmony_answer(
            400,
            "80100001",
            "notification.clickAction is required",
            device,
        ));
    };
    if !matches!(click.get("actionType").and_then(Value::as_u64), Some(0 | 1)) {
        return Err(harmony_answer(
            400,
            "80100001",
            "clickAction.actionType must be 0 or 1",
            device,
        ));
    }
    if let Some(data) = click.get("data")
        && !data.is_object()
    {
        return Err(harmony_answer(
            400,
            "80100001",
            "clickAction.data must be a JSON object",
            device,
        ));
    }
    if let Some(notify_id) = notification.get("notifyId")
        && notify_id.as_u64().is_none_or(|id| id > i32::MAX as u64)
    {
        return Err(harmony_answer(
            400,
            "80100001",
            "notification.notifyId must be 0..=2147483647",
            device,
        ));
    }
    if let Some(app_msg_id) = notification.get("appMessageId")
        && !app_msg_id
            .as_str()
            .is_some_and(|id| (1..=64).contains(&id.len()))
    {
        return Err(harmony_answer(
            400,
            "80100001",
            "notification.appMessageId must be 1..=64 chars",
            device,
        ));
    }
    if let Some(badge) = notification.get("badge") {
        let Some(badge) = badge.as_object() else {
            return Err(harmony_answer(
                400,
                "80100001",
                "notification.badge must be an object",
                device,
            ));
        };
        let valid_set = badge
            .get("setNum")
            .is_none_or(|v| v.as_u64().is_some_and(|n| n <= 99));
        let valid_add = badge
            .get("addNum")
            .is_none_or(|v| v.as_u64().is_some_and(|n| (1..=99).contains(&n)));
        if !valid_set || !valid_add {
            return Err(harmony_answer(
                400,
                "80100001",
                "invalid notification.badge range",
                device,
            ));
        }
    }
    if notification.contains_key("image") {
        notes.push("HarmonyOS 5+ notification sent unverified image".to_owned());
    }
    Ok(())
}

fn check_background_payload(payload: &Map<String, Value>, device: &str) -> Result<(), Answer> {
    check_fields(payload, &["extraData", "proxyData"], "payload")?;
    if !payload.get("extraData").is_some_and(Value::is_string) {
        return Err(harmony_answer(
            400,
            "80100001",
            "payload.extraData string is required for push-type 6",
            device,
        ));
    }
    Ok(())
}

fn check_fields(fields: &Map<String, Value>, known: &[&str], parent: &str) -> Result<(), Answer> {
    if let Some(name) = fields.keys().find(|name| !known.contains(&name.as_str())) {
        return Err(harmony_answer(
            400,
            "80100001",
            &format!("unknown field {name} in {parent}"),
            "",
        ));
    }
    Ok(())
}

fn is_type(headers: &HeaderMap, wanted: &str) -> bool {
    headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(wanted.as_bytes()))
}
