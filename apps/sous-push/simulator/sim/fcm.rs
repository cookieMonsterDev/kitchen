//! Firebase Cloud Messaging and the login of Google for it.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError, RwLock},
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
    Checked, Shared, apns,
    behaviour::{Answer, Behaviour, Limits, hash_of},
    connection::Arrived,
    credentials::{CLIENT_EMAIL, PROJECT_ID, TOKEN_URL},
    jwt::Jwt,
};

const MAX_PAYLOAD_BYTES: usize = 4096;
const MAX_TTL_SECONDS: u64 = 2_419_200;
const ASSERTION_LIFETIME_SECONDS: i64 = 60 * 60;
/// Those that allow sending. A service can ask for others too.
const SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/firebase.messaging",
    "https://www.googleapis.com/auth/cloud-platform",
];
const JWT_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// Google does not promise a length. Real tokens of service accounts have about so many characters.
const ACCESS_TOKEN_CHARACTERS: usize = 1024;

const MAX_TOPICS_PER_PAGE: u32 = 2000;

const QUOTA_PERIOD: Duration = Duration::from_secs(60);

const MESSAGE_FIELDS: [&str; 10] = [
    "fid",
    "token",
    "topic",
    "condition",
    "data",
    "notification",
    "android",
    "android_v2",
    "apns",
    "fcm_options",
];
const NOTIFICATION_FIELDS: [&str; 3] = ["title", "body", "image"];
const ANDROID_FIELDS: [&str; 10] = [
    "priority",
    "ttl",
    "collapse_key",
    "restricted_package_name",
    "data",
    "notification",
    "direct_boot_ok",
    "bandwidth_constrained_ok",
    "restricted_satellite_ok",
    "fcm_options",
];
const ANDROID_NOTIFICATION_FIELDS: [&str; 26] = [
    "title",
    "body",
    "image",
    "icon",
    "color",
    "sound",
    "tag",
    "click_action",
    "channel_id",
    "notification_count",
    "title_loc_key",
    "title_loc_args",
    "body_loc_key",
    "body_loc_args",
    "ticker",
    "sticky",
    "event_time",
    "local_only",
    "notification_priority",
    "visibility",
    "default_sound",
    "default_vibrate_timings",
    "default_light_settings",
    "vibrate_timings",
    "light_settings",
    "proxy",
];
const APNS_FIELDS: [&str; 4] = ["headers", "payload", "fcm_options", "live_activity_token"];

#[derive(Default)]
pub struct Google {
    /// Access tokens and their end.
    tokens: RwLock<HashMap<String, Instant>>,
    project: Mutex<Option<Quota>>,
    devices: Mutex<HashMap<u64, Quota>>,
}

#[derive(Clone, Copy)]
struct Quota {
    since: Instant,
    used: u32,
}

impl Quota {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            used: 0,
        }
    }

    /// The quota is full again a minute after its first use.
    fn allows(&mut self, limit: u32, now: Instant) -> bool {
        if now.duration_since(self.since) >= QUOTA_PERIOD {
            *self = Self::new(now);
        }
        let is_allowed = self.used < limit;
        self.used += u32::from(is_allowed);
        is_allowed
    }
}

pub(super) fn check(shared: &Shared, behaviour: &Behaviour, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    let result = check_message(shared, &behaviour.limits, request, &mut checked);
    checked.refused = result.err();
    checked
}

/// Checks a request for the topics of a device. Another method or path is a mistake of sous-push.
pub(super) fn check_topics(shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    let mut refuse = |note: &str, answer| {
        checked.notes.push(note.to_owned());
        checked.refused = Some(answer);
    };
    let path = request.path.strip_prefix("/v1/projects/");
    let path = path.and_then(|path| path.split_once("/registrations/"));
    let parts = path.and_then(|(project, rest)| {
        let (device, query) = rest.split_once("/topicSubscriptions")?;
        let device = percent_decode_str(device).decode_utf8().ok()?;
        Some((project, device, query))
    });
    if !shared.google.knows(&request.headers) {
        let message = "Request had invalid authentication credentials.";
        let answer = error(401, "UNAUTHENTICATED", message, None);
        refuse("no valid access token", answer);
    } else if let Some((project, device, query)) = parts
        && request.method == Method::GET
    {
        if project != PROJECT_ID {
            let message = "Permission 'cloudmessaging.topicSubscriptions.list' denied on resource \
                           (or it may not exist).";
            let answer = error(403, "PERMISSION_DENIED", message, None);
            refuse("another project", answer);
        }
        let page_size = parameter(query, "pageSize").map(|size| size.parse::<u32>());
        if !matches!(page_size, None | Some(Ok(0..=MAX_TOPICS_PER_PAGE))) {
            refuse(
                "a wrong size of a page",
                bad_request("page_size", "Invalid value."),
            );
        }
        checked.device = device.into_owned();
    } else {
        refuse("an unknown method or path", Answer::new(404));
    }
    checked
}

/// A page of the topics of a device. The token of the next page is its position.
pub(super) fn topics(behaviour: &Behaviour, request: &Arrived, device: &str) -> Answer {
    let topics = behaviour.topics.get(device).map_or(&[][..], Vec::as_slice);
    let query = request.path.split_once('?').map_or("", |(_, query)| query);
    let start = match parameter(query, "pageToken").map(|token| token.parse()) {
        None => 0,
        Some(Ok(start)) if start < topics.len() => start,
        Some(_) => return bad_request("page_token", "Invalid value."),
    };
    let end = topics.len().min(start + behaviour.topics_per_page);
    let page = topics[start..end].iter().map(|topic| {
        let name =
            format!("projects/{PROJECT_ID}/registrations/{device}/topicSubscriptions/{topic}");
        json!({ "name": name, "topicName": topic, "createTime": "2026-01-15T01:30:15.01Z" })
    });
    let mut answer = json!({});
    if end > start {
        answer["topicSubscriptions"] = page.collect();
    }
    if end < topics.len() {
        answer["nextPageToken"] = end.to_string().into();
    }
    Answer::new(200).json(&answer)
}

fn parameter<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    let mut parameters = query.trim_start_matches('?').split('&');
    parameters.find_map(|parameter| parameter.strip_prefix(name)?.strip_prefix('='))
}

pub(super) fn accepted(device: &str) -> Answer {
    let now = Timestamp::now().as_microsecond();
    let id = format!("0:{now}%{:016x}", hash_of((device, now)));
    let name = format!("projects/{PROJECT_ID}/messages/{id}");
    Answer::new(200).json(&json!({ "name": name }))
}

pub(super) fn gone() -> Answer {
    fcm_error(
        404,
        "NOT_FOUND",
        "UNREGISTERED",
        "Requested entity was not found.",
    )
}

/// An error of FCM itself.
pub(super) fn fcm_error(status: u16, name: &str, code: &str, message: &str) -> Answer {
    let detail = json!({
        "@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError",
        "errorCode": code,
    });
    error(status, name, message, Some(detail))
}

/// An error of the layer before FCM has no detail of FCM.
fn error(status: u16, name: &str, message: &str, detail: Option<Value>) -> Answer {
    let mut error = json!({ "code": status, "message": message, "status": name });
    if let Some(detail) = detail {
        error["details"] = json!([detail]);
    }
    Answer::new(status).json(&json!({ "error": error }))
}

fn bad_request(field: &str, message: &str) -> Answer {
    let detail = json!({
        "@type": "type.googleapis.com/google.rpc.BadRequest",
        "fieldViolations": [{ "field": field, "description": message }],
    });
    error(400, "INVALID_ARGUMENT", message, Some(detail))
}

fn invalid(message: &str) -> Answer {
    fcm_error(400, "INVALID_ARGUMENT", "INVALID_ARGUMENT", message)
}

fn check_message(
    shared: &Shared,
    limits: &Limits,
    request: &Arrived,
    checked: &mut Checked,
) -> Result<(), Answer> {
    let refuse = |checked: &mut Checked, note: &str, answer: Answer| {
        checked.notes.push(note.to_owned());
        answer
    };
    if !shared.google.knows(&request.headers) {
        let message = "Request had invalid authentication credentials.";
        let answer = error(401, "UNAUTHENTICATED", message, None);
        return Err(refuse(checked, "no valid access token", answer));
    }
    let path = request.path.strip_prefix("/v1/projects/");
    let project = path.and_then(|path| path.strip_suffix("/messages:send"));
    let Some(project) = project.filter(|_| request.method == Method::POST) else {
        let answer = Answer::new(404).header("content-type", "text/html; charset=UTF-8");
        return Err(refuse(checked, "an unknown method or path", answer));
    };
    if project != PROJECT_ID {
        let message =
            "Permission 'cloudmessaging.messages.create' denied on resource (or it may not exist).";
        let answer = error(403, "PERMISSION_DENIED", message, None);
        return Err(refuse(checked, "another project", answer));
    }
    if !shared.google.allows_project(limits, Instant::now()) {
        let message = "Quota exceeded for quota metric 'Send requests' and limit 'Send requests per minute' of service 'fcm.googleapis.com'.";
        let answer = error(429, "RESOURCE_EXHAUSTED", message, None);
        return Err(match limits.retry_after_seconds {
            Some(seconds) => answer.retry_after(seconds),
            None => answer,
        });
    }
    if !is_type(&request.headers, "application/json") {
        checked.notes.push("no content type of JSON".to_owned());
    }
    let content = serde_json::from_slice(&request.body).unwrap_or_default();
    checked.content = content;
    let mut notes = Vec::new();
    let result = check_content(&checked.content, &mut checked.device, &mut notes);
    checked.notes.append(&mut notes);
    result.inspect_err(|answer| {
        checked.notes.push(format!("answered {}", answer.body));
    })?;
    if !shared
        .google
        .allows_device(limits, &checked.device, Instant::now())
    {
        let message = "Device quota exceeded.";
        return Err(fcm_error(
            429,
            "RESOURCE_EXHAUSTED",
            "QUOTA_EXCEEDED",
            message,
        ));
    }
    Ok(())
}

impl Google {
    fn knows(&self, headers: &HeaderMap) -> bool {
        let value = headers.get(AUTHORIZATION);
        let token = value.and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "));
        let tokens = self.tokens.read().unwrap_or_else(PoisonError::into_inner);
        let end = token.and_then(|token| tokens.get(token));
        end.is_some_and(|&end| Instant::now() < end)
    }

    fn allows_project(&self, limits: &Limits, now: Instant) -> bool {
        let Some(limit) = limits.project_per_minute else {
            return true;
        };
        let mut quota = self.project.lock().unwrap_or_else(PoisonError::into_inner);
        quota.get_or_insert(Quota::new(now)).allows(limit, now)
    }

    fn allows_device(&self, limits: &Limits, device: &str, now: Instant) -> bool {
        let Some(limit) = limits.device_per_minute else {
            return true;
        };
        let mut quotas = self.devices.lock().unwrap_or_else(PoisonError::into_inner);
        let quota = quotas.entry(hash_of(device)).or_insert(Quota::new(now));
        quota.allows(limit, now)
    }

    /// Makes all access tokens invalid, as Google does with a key that was deleted.
    pub(super) fn forget_tokens(&self) {
        let mut tokens = self.tokens.write().unwrap_or_else(PoisonError::into_inner);
        tokens.clear();
    }

    fn new_token(&self, seconds: u32) -> String {
        let mut token = String::with_capacity(ACCESS_TOKEN_CHARACTERS);
        token.push_str("ya29.");
        token.extend(
            std::iter::repeat_with(fastrand::alphanumeric).take(ACCESS_TOKEN_CHARACTERS - 5),
        );
        let end = Instant::now() + Duration::from_secs(seconds.into());
        let mut tokens = self.tokens.write().unwrap_or_else(PoisonError::into_inner);
        tokens.insert(token.clone(), end);
        token
    }
}

fn is_type(headers: &HeaderMap, wanted: &str) -> bool {
    let value = headers.get(CONTENT_TYPE);
    value.is_some_and(|value| value.as_bytes().starts_with(wanted.as_bytes()))
}

fn check_content(
    content: &Value,
    device: &mut String,
    notes: &mut Vec<String>,
) -> Result<(), Answer> {
    let Some(content) = content.as_object() else {
        return Err(bad_request("", "Invalid JSON payload received."));
    };
    check_fields(content, &["message", "validate_only"], "")?;
    let Some(message) = content.get("message").and_then(Value::as_object) else {
        return Err(bad_request("message", "The message is missing."));
    };
    check_fields(message, &MESSAGE_FIELDS, "message")?;
    let targets = ["fid", "token", "topic", "condition"].map(|name| message.get(name));
    let mut targets = targets.into_iter().flatten();
    let target = targets.next().and_then(Value::as_str);
    let Some(target) = target.filter(|target| !target.is_empty()) else {
        return Err(invalid("Recipient of the message is not set."));
    };
    if targets.next().is_some() {
        let text = "Invalid value: the oneof field 'target' is already set.";
        return Err(bad_request("message", text));
    }
    target.clone_into(device);
    if message.contains_key("topic") || message.contains_key("condition") {
        notes.push("a topic instead of a device".to_owned());
    }
    // Only the old tokens have a colon and more than 22 characters.
    if message.contains_key("fid") && (target.contains(':') || target.len() > 22) {
        return Err(invalid(
            "The registration token is not a valid Firebase Installation ID",
        ));
    }
    if message.contains_key("android") && message.contains_key("android_v2") {
        return Err(invalid("Only one of android and android_v2 may be set."));
    }

    let mut bytes = 0;
    if let Some(data) = message.get("data") {
        bytes += check_data(data, "message.data")?;
    }
    if let Some(notification) = message.get("notification") {
        let notification = object(notification, "message.notification")?;
        check_fields(notification, &NOTIFICATION_FIELDS, "message.notification")?;
        if let Some(image) = notification.get("image")
            && !image
                .as_str()
                .is_some_and(|url| url.starts_with("https://"))
        {
            notes.push("message.notification.image is not an https URL".to_owned());
        }
        bytes += text_bytes(notification);
    }
    if let Some(android) = message.get("android") {
        let android_obj = object(android, "message.android")?;
        bytes += check_android(android_obj, notes)?;
        if !android["priority"].is_string() {
            notes.push("no priority for Android".to_owned());
        }
        let is_data_only =
            !message.contains_key("notification") && !android_obj.contains_key("notification");
        let is_silent = message
            .get("data")
            .and_then(|data| data["sous_push"].as_str())
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .is_some_and(|sous| sous["silent"] == true);
        if is_data_only
            && is_silent
            && android["priority"]
                .as_str()
                .is_some_and(|priority| priority.eq_ignore_ascii_case("high"))
        {
            notes.push("silent Android message used HIGH priority".to_owned());
        }
    }
    if let Some(apns) = message.get("apns") {
        let apns = object(apns, "message.apns")?;
        bytes += check_apns(apns, message.get("notification"), notes)?;
    } else if !message.contains_key("android") {
        notes.push("neither android nor apns".to_owned());
    }
    if bytes > MAX_PAYLOAD_BYTES {
        return Err(invalid("Message is too big."));
    }
    Ok(())
}

fn object<'a>(value: &'a Value, name: &str) -> Result<&'a Map<String, Value>, Answer> {
    let message = format!("Invalid value at '{name}': it is not an object.");
    value.as_object().ok_or_else(|| bad_request(name, &message))
}

fn check_fields(fields: &Map<String, Value>, known: &[&str], parent: &str) -> Result<(), Answer> {
    let unknown = fields.keys().find(|name| !known.contains(&name.as_str()));
    match unknown {
        Some(name) => Err(bad_request(
            parent,
            &format!(
                "Invalid JSON payload received. Unknown name \"{name}\" at '{parent}': Cannot find field."
            ),
        )),
        None => Ok(()),
    }
}

/// Returns how many bytes of the limit the data takes.
fn check_data(data: &Value, name: &str) -> Result<usize, Answer> {
    let data = object(data, name)?;
    for (index, (key, value)) in data.iter().enumerate() {
        if !value.is_string() {
            let field = format!("{name}[{index}].value");
            let message = format!("Invalid value at '{field}' (TYPE_STRING), {value}");
            return Err(bad_request(&field, &message));
        }
        let is_reserved = ["from", "gcm", "message_type"].contains(&key.as_str())
            || key.starts_with("google")
            || key.starts_with("gcm.");
        if is_reserved {
            return Err(invalid(&format!("Invalid data payload key: {key}")));
        }
    }
    Ok(text_bytes(data))
}

fn check_android(android: &Map<String, Value>, notes: &mut Vec<String>) -> Result<usize, Answer> {
    check_fields(android, &ANDROID_FIELDS, "message.android")?;
    if let Some(priority) = android.get("priority")
        && !["NORMAL", "HIGH", "normal", "high"].contains(&priority.as_str().unwrap_or_default())
    {
        let message = format!("Invalid value at 'message.android.priority', {priority}");
        return Err(bad_request("message.android.priority", &message));
    }
    if let Some(ttl) = android.get("ttl")
        && !is_ttl(ttl)
    {
        let message =
            "Invalid value at 'message.android.ttl' (type.googleapis.com/google.protobuf.Duration)";
        return Err(bad_request("message.android.ttl", message));
    }
    let mut bytes = 0;
    if let Some(data) = android.get("data") {
        bytes += check_data(data, "message.android.data")?;
    }
    if let Some(notification) = android.get("notification") {
        let name = "message.android.notification";
        let notification = object(notification, name)?;
        check_fields(notification, &ANDROID_NOTIFICATION_FIELDS, name)?;
        if let Some(count) = notification.get("notification_count")
            && !count.is_u64()
        {
            return Err(bad_request(
                "message.android.notification.notification_count",
                "Invalid value (TYPE_INT32)",
            ));
        }
        if let Some(sound) = notification.get("sound")
            && sound.as_str().is_none_or(str::is_empty)
        {
            notes.push("empty android.notification.sound".to_owned());
        }
        if let Some(image) = notification.get("image")
            && !image
                .as_str()
                .is_some_and(|url| url.starts_with("https://"))
        {
            notes.push("android.notification.image is not an https URL".to_owned());
        }
        bytes += text_bytes(notification);
    }
    Ok(bytes)
}

fn is_ttl(ttl: &Value) -> bool {
    let seconds = ttl.as_str().and_then(|ttl| ttl.strip_suffix('s'));
    let seconds = seconds.and_then(|seconds| seconds.parse::<f64>().ok());
    seconds.is_some_and(|seconds| (0.0..=MAX_TTL_SECONDS as f64).contains(&seconds))
}

fn check_apns(
    apns: &Map<String, Value>,
    notification: Option<&Value>,
    notes: &mut Vec<String>,
) -> Result<usize, Answer> {
    check_fields(apns, &APNS_FIELDS, "message.apns")?;
    if let Some(headers) = apns.get("headers") {
        let headers = object(headers, "message.apns.headers")?;
        if headers.values().any(|value| !value.is_string()) {
            let name = "message.apns.headers";
            return Err(bad_request(name, "Invalid value (TYPE_STRING)"));
        }
    }
    if let Some(live_token) = apns.get("live_activity_token") {
        let valid = live_token.as_str().is_some_and(|token| {
            !token.is_empty()
                && token.len().is_multiple_of(2)
                && token.bytes().all(|b| b.is_ascii_hexdigit())
        });
        if !valid {
            return Err(bad_request(
                "message.apns.live_activity_token",
                "Invalid live_activity_token",
            ));
        }
    }
    let Some(payload) = apns.get("payload") else {
        return Ok(0);
    };
    let headers = apns.get("headers");
    let push_type = headers.and_then(|headers| headers["apns-push-type"].as_str());
    let priority = headers.and_then(|headers| headers["apns-priority"].as_str());
    if apns.contains_key("live_activity_token") && push_type != Some("liveactivity") {
        notes.push("live_activity_token requires apns-push-type: liveactivity".to_owned());
    }
    if push_type == Some("background") && !matches!(priority, Some("5" | "1")) {
        notes.push("apns background push through FCM must use priority 5".to_owned());
    }
    let mut aps = payload["aps"].clone();
    // Google fills in the common title and text where the payload has none.
    if let (Some(notification), Some(keys)) = (notification, aps.as_object_mut()) {
        let alert = || json!({ "title": notification["title"], "body": notification["body"] });
        keys.entry("alert").or_insert_with(alert);
    }
    apns::check_aps(&aps, push_type.unwrap_or("alert"), notes);
    Ok(payload.to_string().len())
}

/// The bytes of all keys and values.
fn text_bytes(fields: &Map<String, Value>) -> usize {
    let bytes = fields.iter().map(|(key, value)| {
        let value = match value {
            Value::String(text) => text.len(),
            other => other.to_string().len(),
        };
        key.len() + value
    });
    bytes.sum()
}

/// `POST /token`: an access token for an assertion that the service account signed.
pub(super) fn log_in(shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    if let Err((error, description)) = check_login(shared, request) {
        checked
            .notes
            .push(format!("a login with {error}: {description}"));
        let body = json!({ "error": error, "error_description": description });
        checked.refused = Some(Answer::new(400).json(&body));
    }
    checked
}

pub(super) fn logged_in(shared: &Shared, behaviour: &Behaviour) -> Answer {
    let seconds = behaviour.access_token_seconds;
    Answer::new(200).json(&json!({
        "access_token": shared.google.new_token(seconds),
        "expires_in": seconds,
        "token_type": "Bearer",
    }))
}

fn check_login(shared: &Shared, request: &Arrived) -> Result<(), (&'static str, &'static str)> {
    if request.method != Method::POST || request.path != "/token" {
        return Err(("invalid_request", "Unknown method or path."));
    }
    if !is_type(&request.headers, "application/x-www-form-urlencoded") {
        return Err(("invalid_request", "The body is no form."));
    }
    let form = std::str::from_utf8(&request.body).unwrap_or_default();
    let field = |name: &str| {
        let mut fields = form.split('&').filter_map(|field| field.split_once('='));
        let (_, value) = fields.find(|(known, _)| *known == name)?;
        let value = percent_decode_str(value).decode_utf8().ok()?;
        Some(value.into_owned())
    };
    if field("grant_type").as_deref() != Some(JWT_GRANT) {
        return Err(("unsupported_grant_type", "Invalid grant_type."));
    }
    let assertion = field("assertion").unwrap_or_default();
    let jwt = Jwt::read(&assertion).ok_or(("invalid_grant", "Bad Request"))?;
    if !jwt.is_rs256(shared.credentials.service_account_key.public_key_raw()) {
        return Err(("invalid_grant", "Invalid JWT Signature."));
    }
    if jwt.claims["iss"] != CLIENT_EMAIL {
        return Err(("invalid_grant", "Invalid grant: account not found"));
    }
    let scope = jwt.claims["scope"].as_str().unwrap_or_default();
    if !scope.split(' ').any(|scope| SCOPES.contains(&scope)) {
        return Err((
            "invalid_scope",
            "Invalid OAuth scope or ID token audience provided.",
        ));
    }
    if jwt.claims["aud"] != TOKEN_URL {
        return Err(("invalid_grant", "Invalid JWT: Failed audience check."));
    }
    let now = Timestamp::now().as_second();
    let (issued_at, end) = (jwt.time("iat"), jwt.time("exp"));
    let is_short_lived = issued_at.zip(end).is_some_and(|(issued_at, end)| {
        end - issued_at <= ASSERTION_LIFETIME_SECONDS && issued_at - 300 <= now && now < end
    });
    if !is_short_lived {
        let description = "Invalid JWT: Token must be a short-lived token (60 minutes) and in a reasonable timeframe. Check your iat and exp values in the JWT claim.";
        return Err(("invalid_grant", description));
    }
    Ok(())
}
