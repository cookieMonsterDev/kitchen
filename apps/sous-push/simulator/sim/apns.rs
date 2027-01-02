//! The Apple Push Notification service, for requests to devices.

use std::time::{Duration, Instant};

use http::{HeaderMap, Method, header::AUTHORIZATION};
use jiff::Timestamp;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Checked, Shared,
    behaviour::{Answer, Behaviour, Service, hash_of},
    connection::{Arrived, Connection},
    credentials::{PRODUCTION_KEY_ID, SANDBOX_KEY_ID, TEAM_ID, TOPICS},
    jwt::Jwt,
};

const MAX_PAYLOAD_BYTES: usize = 4096;
const MAX_VOIP_PAYLOAD_BYTES: usize = 5120;
const MAX_BROADCAST_PAYLOAD_BYTES: usize = 5120;
const MAX_COLLAPSE_ID_BYTES: usize = 64;
const TOKEN_LIFETIME_SECONDS: i64 = 60 * 60;
const TOKEN_UPDATE_INTERVAL: Duration = Duration::from_secs(20 * 60);

/// Later than any time in seconds that makes sense, earlier than any in milliseconds.
const LATEST_EXPIRATION: u64 = 100_000_000_000;

const HEADERS: [&str; 6] = [
    "apns-topic",
    "apns-push-type",
    "apns-id",
    "apns-expiration",
    "apns-priority",
    "apns-collapse-id",
];

/// What follows the bundle ID in the topic of each push type.
const SUFFIXES: [(&str, &str); 11] = [
    ("alert", ""),
    ("background", ""),
    ("liveactivity", ".push-type.liveactivity"),
    ("widgets", ".push-type.widgets"),
    ("controls", ".push-type.controls"),
    ("location", ".location-query"),
    ("voip", ".voip"),
    ("pushtotalk", ".voip-ptt"),
    ("complication", ".complication"),
    ("fileprovider", ".pushkit.fileprovider"),
    ("accessory", ".push-type.accessory"),
];

const APS_KEYS: [&str; 21] = [
    "alert",
    "badge",
    "sound",
    "thread-id",
    "category",
    "content-available",
    "mutable-content",
    "target-content-id",
    "interruption-level",
    "relevance-score",
    "filter-criteria",
    "stale-date",
    "content-state",
    "timestamp",
    "event",
    "dismissal-date",
    "attributes-type",
    "attributes",
    "input-push-token",
    "input-push-channel",
    "content-changed",
];

const ALERT_KEYS: [&str; 10] = [
    "title",
    "subtitle",
    "body",
    "launch-image",
    "title-loc-key",
    "title-loc-args",
    "subtitle-loc-key",
    "subtitle-loc-args",
    "loc-key",
    "loc-args",
];

const LIVEACTIVITY_ALERT_KEYS: [&str; 11] = [
    "title",
    "subtitle",
    "body",
    "sound",
    "launch-image",
    "title-loc-key",
    "title-loc-args",
    "subtitle-loc-key",
    "subtitle-loc-args",
    "loc-key",
    "loc-args",
];

/// What APNs remembers about a connection.
#[derive(Default)]
pub struct Session {
    key_id: Option<&'static str>,
    tokens: Vec<u64>,
    updated_at: Option<Instant>,
    bad_tokens: u32,
}

/// The signing key and the time of a token with a correct signature.
#[derive(Clone, Copy)]
pub struct Signed {
    key_id: &'static str,
    issued_at: i64,
}

pub(super) struct Refused(pub(super) u16, pub(super) &'static str);

pub(super) fn check(
    shared: &Shared,
    behaviour: &Behaviour,
    connection: &Connection,
    request: &Arrived,
) -> Checked {
    let mut checked = Checked::default();
    let authorized = authorize(shared, connection, request);
    if authorized.is_ok() {
        connection.allow_streams(behaviour.streams);
    }
    if let Err(Refused(status, reason)) =
        authorized.and_then(|()| check_request(shared, request, &mut checked))
    {
        checked.notes.push(format!("answered {status} {reason}"));
        checked.refused = Some(refused(status, reason));
    }
    checked
}

/// Validates an APNs ES256 JWT for the channel management host (accepting either production or
/// sandbox keys) and returns `"production"` or `"sandbox"`.
pub(super) fn authorize_channel_request(
    shared: &Shared,
    headers: &HeaderMap,
) -> Result<&'static str, (u16, &'static str)> {
    let value = headers
        .get(AUTHORIZATION)
        .ok_or((403, "MissingProviderToken"))?;
    let token = value.to_str().ok().and_then(|value| {
        let (scheme, token) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then_some(token)
    });
    let token = token.ok_or((403, "InvalidProviderToken"))?;
    let signed = shared.apns_tokens.get(token, || signed(shared, token));
    let signed = signed.ok_or((403, "InvalidProviderToken"))?;
    let age = Timestamp::now().as_second() - signed.issued_at;
    if age > TOKEN_LIFETIME_SECONDS {
        return Err((403, "ExpiredProviderToken"));
    }
    if age < -TOKEN_LIFETIME_SECONDS {
        return Err((403, "InvalidProviderToken"));
    }
    Ok(if signed.key_id == SANDBOX_KEY_ID {
        "sandbox"
    } else {
        "production"
    })
}

pub(super) fn refused(status: u16, reason: &str) -> Answer {
    Answer::new(status).json(&json!({ "reason": reason }))
}

pub(super) fn gone() -> Answer {
    let timestamp = Timestamp::now().as_millisecond();
    Answer::new(410).json(&json!({ "reason": "Unregistered", "timestamp": timestamp }))
}

/// Adds what each answer has, and ends a connection with too many bad tokens.
pub(super) fn finish(
    behaviour: &Behaviour,
    connection: &Connection,
    request: &Arrived,
    mut answer: Answer,
) -> Answer {
    let is_broadcast = request.path.starts_with("/4/broadcasts/");
    if is_broadcast {
        let has_req_id = answer
            .headers
            .iter()
            .any(|(name, _)| name == "apns-request-id");
        if !has_req_id {
            let sent = request.headers.get("apns-request-id");
            let id = match sent.and_then(|id| id.to_str().ok()) {
                Some(id) => id.to_owned(),
                None => Uuid::now_v7().to_string(),
            };
            answer = answer.header("apns-request-id", id);
        }
        answer = answer.header("apns-unique-id", Uuid::now_v7().to_string());
        return answer;
    }
    let has_id = answer.headers.iter().any(|(name, _)| name == "apns-id");
    if !has_id {
        let sent = request.headers.get("apns-id");
        let id = match sent.and_then(|id| id.to_str().ok()) {
            Some(id) => id.to_owned(),
            None => Uuid::now_v7().to_string(),
        };
        answer = answer.header("apns-id", id);
    }
    if request.service == Service::ApnsSandbox {
        answer = answer.header("apns-unique-id", Uuid::now_v7().to_string());
    }
    if let Some(allowed) = behaviour.bad_tokens_per_connection
        && answer.body.contains("BadDeviceToken")
    {
        let bad_tokens = connection.with_session(|session| {
            session.bad_tokens += 1;
            session.bad_tokens
        });
        if bad_tokens >= allowed {
            connection.go_away(bytes::Bytes::from_static(br#"{"reason":"BadDeviceToken"}"#));
        }
    }
    answer
}

fn authorize(shared: &Shared, connection: &Connection, request: &Arrived) -> Result<(), Refused> {
    let value = request.headers.get(AUTHORIZATION);
    let value = value.ok_or(Refused(403, "MissingProviderToken"))?;
    let token = value.to_str().ok().and_then(|value| {
        let (scheme, token) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then_some(token)
    });
    let token = token.ok_or(Refused(403, "InvalidProviderToken"))?;
    let signed = shared.apns_tokens.get(token, || signed(shared, token));
    let signed = signed.ok_or(Refused(403, "InvalidProviderToken"))?;

    let wanted = match request.service {
        Service::ApnsSandbox => SANDBOX_KEY_ID,
        _ => PRODUCTION_KEY_ID,
    };
    if signed.key_id != wanted {
        return Err(Refused(403, "BadEnvironmentKeyIdInToken"));
    }
    let age = Timestamp::now().as_second() - signed.issued_at;
    if age > TOKEN_LIFETIME_SECONDS {
        return Err(Refused(403, "ExpiredProviderToken"));
    }
    // Apple does not say how far a clock may be ahead.
    if age < -TOKEN_LIFETIME_SECONDS {
        return Err(Refused(403, "InvalidProviderToken"));
    }
    connection.with_session(|session| session.use_token(signed.key_id, token, Instant::now()))
}

fn signed(shared: &Shared, token: &str) -> Option<Signed> {
    let jwt = Jwt::read(token)?;
    let credentials = &shared.credentials;
    let (key_id, key) = match jwt.header["kid"].as_str()? {
        PRODUCTION_KEY_ID => (PRODUCTION_KEY_ID, &credentials.production_key),
        SANDBOX_KEY_ID => (SANDBOX_KEY_ID, &credentials.sandbox_key),
        _ => return None,
    };
    let is_valid = jwt.is_es256(key.public_key_raw()) && jwt.claims["iss"] == TEAM_ID;
    is_valid.then_some(Signed {
        key_id,
        issued_at: jwt.time("iat")?,
    })
}

impl Session {
    /// One new token is allowed in 20 minutes. The first one of the connection does not count.
    fn use_token(
        &mut self,
        key_id: &'static str,
        token: &str,
        now: Instant,
    ) -> Result<(), Refused> {
        if self.key_id.is_some_and(|used| used != key_id) {
            return Err(Refused(403, "UnrelatedKeyIdInToken"));
        }
        let token = hash_of(token);
        if self.tokens.contains(&token) {
            return Ok(());
        }
        if !self.tokens.is_empty() {
            let is_early = |at| now.duration_since(at) < TOKEN_UPDATE_INTERVAL;
            if self.updated_at.is_some_and(is_early) {
                return Err(Refused(429, "TooManyProviderTokenUpdates"));
            }
            self.updated_at = Some(now);
        }
        self.key_id = Some(key_id);
        self.tokens.push(token);
        Ok(())
    }
}

fn check_request(shared: &Shared, request: &Arrived, checked: &mut Checked) -> Result<(), Refused> {
    if request.method != Method::POST {
        return Err(Refused(405, "MethodNotAllowed"));
    }
    if let Some(bundle_id) = request.path.strip_prefix("/4/broadcasts/apps/") {
        return check_broadcast_request(shared, bundle_id, request, checked);
    }
    let device = request.path.strip_prefix("/3/device/");
    let device = device.ok_or(Refused(404, "BadPath"))?;
    if device.is_empty() {
        return Err(Refused(400, "MissingDeviceToken"));
    }
    device.clone_into(&mut checked.device);
    if device.len() % 2 != 0 || !device.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Refused(400, "BadDeviceToken"));
    }
    let push_type = check_headers(&request.headers, &mut checked.notes)?;
    check_payload(&request.body, push_type, MAX_PAYLOAD_BYTES, checked)
}

fn check_broadcast_request(
    shared: &Shared,
    bundle_id: &str,
    request: &Arrived,
    checked: &mut Checked,
) -> Result<(), Refused> {
    if bundle_id.is_empty() || bundle_id.contains('/') {
        return Err(Refused(404, "BadPath"));
    }
    if !TOPICS.contains(&bundle_id) {
        return Err(Refused(400, "TopicDisallowed"));
    }
    let headers = &request.headers;
    if headers.contains_key("apns-topic") {
        checked
            .notes
            .push("broadcast push must not include apns-topic".to_owned());
    }
    if headers.contains_key("content-encoding") {
        checked.notes.push("a compressed body".to_owned());
    }
    const BROADCAST_HEADERS: [&str; 5] = [
        "apns-channel-id",
        "apns-push-type",
        "apns-expiration",
        "apns-priority",
        "apns-request-id",
    ];
    let mut values = [None; BROADCAST_HEADERS.len()];
    for (name, value) in BROADCAST_HEADERS.iter().zip(&mut values) {
        let mut found = headers.get_all(*name).iter();
        *value = found.next().map(|v| v.to_str().unwrap_or_default());
        if found.next().is_some() {
            return Err(Refused(400, "DuplicateHeaders"));
        }
    }
    let [channel_id, push_type, expiration, priority, request_id] = values;
    let channel_id = channel_id.ok_or(Refused(400, "MissingChannelId"))?;
    if channel_id.is_empty() {
        return Err(Refused(400, "BadChannelId"));
    }
    checked.device = channel_id.to_owned();
    let push_type = push_type.ok_or(Refused(400, "MissingPushType"))?;
    if push_type != "liveactivity" {
        return Err(Refused(400, "InvalidPushType"));
    }
    let expiration = expiration.ok_or(Refused(400, "BadExpirationDate"))?;
    let exp_secs = expiration
        .parse::<u64>()
        .ok()
        .filter(|&s| s < LATEST_EXPIRATION)
        .ok_or(Refused(400, "BadExpirationDate"))?;
    let priority = priority.ok_or(Refused(400, "BadPriority"))?;
    if !matches!(priority, "10" | "5" | "1") {
        return Err(Refused(400, "BadPriority"));
    }
    if request_id.is_some_and(|id| !is_canonical_uuid(id)) {
        return Err(Refused(400, "BadMessageId"));
    }

    let Some(channel) = shared.apns_channels.get(channel_id) else {
        return Err(Refused(400, "ChannelNotRegistered"));
    };
    if channel.bundle_id != bundle_id {
        return Err(Refused(403, "TopicMismatch"));
    }
    if channel.stores == 0 && exp_secs != 0 {
        return Err(Refused(400, "BadExpirationDate"));
    }
    check_payload(
        &request.body,
        push_type,
        MAX_BROADCAST_PAYLOAD_BYTES,
        checked,
    )?;
    if checked.content["aps"]["event"].as_str() == Some("start") {
        checked
            .notes
            .push("broadcast push cannot start a Live Activity".to_owned());
    }
    Ok(())
}

/// Returns the push type, `alert` when there is none.
fn check_headers<'a>(headers: &'a HeaderMap, notes: &mut Vec<String>) -> Result<&'a str, Refused> {
    for name in headers.keys().map(|name| name.as_str()) {
        if name.starts_with("apns-") && !HEADERS.contains(&name) {
            notes.push(format!("the unknown header {name}"));
        }
    }
    if headers.contains_key("content-encoding") {
        notes.push("a compressed body".to_owned());
    }
    let mut values = [None; HEADERS.len()];
    for (name, value) in HEADERS.iter().zip(&mut values) {
        let mut found = headers.get_all(*name).iter();
        *value = found.next().map(|value| value.to_str().unwrap_or_default());
        if found.next().is_some() {
            return Err(Refused(400, "DuplicateHeaders"));
        }
    }
    let [topic, push_type, id, expiration, priority, collapse_id] = values;

    let topic = topic.ok_or(Refused(400, "MissingTopic"))?;
    if push_type.is_none() {
        notes.push("no apns-push-type".to_owned());
    }
    let push_type = push_type.unwrap_or("alert");
    let suffix = SUFFIXES.iter().find(|(known, _)| *known == push_type);
    let (_, suffix) = suffix.ok_or(Refused(400, "InvalidPushType"))?;
    let bundle_id = topic.strip_suffix(suffix);
    let bundle_id = bundle_id.ok_or(Refused(400, "BadTopic"))?;
    if !TOPICS.contains(&bundle_id) {
        return Err(Refused(400, "TopicDisallowed"));
    }
    if id.is_some_and(|id| !is_canonical_uuid(id)) {
        return Err(Refused(400, "BadMessageId"));
    }
    let is_time = |value: &str| {
        let seconds = value.parse::<u64>();
        seconds.is_ok_and(|seconds| seconds < LATEST_EXPIRATION)
    };
    if expiration.is_some_and(|value| !is_time(value)) {
        return Err(Refused(400, "BadExpirationDate"));
    }
    let is_priority = match priority {
        Some("10") | None => push_type != "background",
        Some("5" | "1") => true,
        Some(_) => false,
    };
    if !is_priority {
        return Err(Refused(400, "BadPriority"));
    }
    if collapse_id.is_some_and(|id| id.is_empty() || id.len() > MAX_COLLAPSE_ID_BYTES) {
        return Err(Refused(400, "BadCollapseId"));
    }
    Ok(push_type)
}

pub(super) fn is_canonical_uuid(id: &str) -> bool {
    Uuid::try_parse(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

/// Apple refuses little of a payload, and shows nothing or something else when it is wrong. So most
/// problems are only noted.
fn check_payload(
    body: &[u8],
    push_type: &str,
    default_limit: usize,
    checked: &mut Checked,
) -> Result<(), Refused> {
    let limit = match push_type {
        "voip" => MAX_VOIP_PAYLOAD_BYTES,
        _ => default_limit,
    };
    if body.len() > limit {
        return Err(Refused(413, "PayloadTooLarge"));
    }
    let content: Option<Value> = serde_json::from_slice(body).ok();
    let content = content.filter(Value::is_object);
    checked.content = content.ok_or(Refused(400, "PayloadEmpty"))?;
    if push_type == "fileprovider" {
        return Ok(());
    }
    let notes = &mut checked.notes;
    check_aps(&checked.content["aps"], push_type, notes);
    check_sous_push(&checked.content, push_type, notes);
    Ok(())
}

fn check_sous_push(content: &Value, push_type: &str, notes: &mut Vec<String>) {
    let Some(sous) = content.get("sous_push").and_then(Value::as_object) else {
        return;
    };
    if let Some(sealed) = sous.get("sealed") {
        if sealed.as_str().is_none_or(str::is_empty) {
            notes.push("sous_push.sealed must be a non-empty string".to_owned());
        }
        if push_type == "alert" && content["aps"]["mutable-content"] != 1 {
            notes.push("sealed without aps.mutable-content = 1".to_owned());
        }
    }
    if let Some(image) = sous.get("image") {
        if !image
            .as_str()
            .is_some_and(|url| url.starts_with("https://"))
        {
            notes.push("sous_push.image is not an https URL".to_owned());
        }
        if push_type == "alert" && content["aps"]["mutable-content"] != 1 {
            notes.push("image without aps.mutable-content = 1".to_owned());
        }
    }
    if let Some(actions) = sous.get("actions") {
        let valid = actions.as_array().is_some_and(|list| {
            !list.is_empty()
                && list.len() <= 3
                && list.iter().all(|action| {
                    action["id"].as_str().is_some_and(|text| !text.is_empty())
                        && action["title"]
                            .as_str()
                            .is_some_and(|text| !text.is_empty())
                })
        });
        if !valid {
            notes.push("invalid sous_push.actions".to_owned());
        }
    }
}

pub(super) fn check_aps(aps: &Value, push_type: &str, notes: &mut Vec<String>) {
    let Some(keys) = aps.as_object() else {
        notes.push("no aps in the payload".to_owned());
        return;
    };
    for key in keys.keys().filter(|key| !APS_KEYS.contains(&key.as_str())) {
        notes.push(format!("the unknown key aps.{key}"));
    }
    if let Some(alert) = aps["alert"].as_object() {
        let allowed_alert_keys: &[&str] = if push_type == "liveactivity" {
            &LIVEACTIVITY_ALERT_KEYS
        } else {
            &ALERT_KEYS
        };
        for key in alert
            .keys()
            .filter(|key| !allowed_alert_keys.contains(&key.as_str()))
        {
            notes.push(format!("the unknown key aps.alert.{key}"));
        }
    }
    if push_type == "liveactivity" {
        if !aps["timestamp"].is_i64() && !aps["timestamp"].is_u64() {
            notes.push("liveactivity missing aps.timestamp".to_owned());
        }
        let event = aps["event"].as_str();
        if !matches!(event, Some("start" | "update" | "end")) {
            notes.push("liveactivity invalid aps.event".to_owned());
        }
        if !aps["content-state"].is_object() {
            notes.push("liveactivity missing aps.content-state object".to_owned());
        }
        if event == Some("start") {
            if aps["attributes-type"].as_str().is_none_or(str::is_empty) {
                notes.push("liveactivity start missing aps.attributes-type".to_owned());
            }
            if !aps["attributes"].is_object() {
                notes.push("liveactivity start missing aps.attributes object".to_owned());
            }
        }
        if let Some(channel) = keys.get("input-push-channel")
            && channel.as_str().is_none_or(str::is_empty)
        {
            notes.push("invalid aps.input-push-channel".to_owned());
        }
        if let Some(stale) = keys.get("stale-date")
            && !stale.is_i64()
            && !stale.is_u64()
        {
            notes.push("invalid aps.stale-date".to_owned());
        }
        if let Some(dismissal) = keys.get("dismissal-date")
            && !dismissal.is_i64()
            && !dismissal.is_u64()
        {
            notes.push("invalid aps.dismissal-date".to_owned());
        }
    }
    let is_shown = ["alert", "badge", "sound"]
        .iter()
        .any(|key| keys.contains_key(*key));
    if push_type == "alert" && !is_shown {
        notes.push("a push of the type alert that shows nothing".to_owned());
    }
    if push_type == "background" && (is_shown || aps["content-available"] != 1) {
        notes.push("a push of the type background that is not a silent update".to_owned());
    }
    if push_type == "background" && keys.contains_key("mutable-content") {
        notes.push("mutable-content does not run for background pushes".to_owned());
    }
    let is_right = |key: &str, check: fn(&Value) -> bool| keys.get(key).is_none_or(check);
    let wrong = [
        (
            "alert",
            is_right("alert", |alert| alert.is_string() || alert.is_object()),
        ),
        ("badge", is_right("badge", Value::is_u64)),
        (
            "sound",
            is_right("sound", |sound| sound.is_string() || sound.is_object()),
        ),
        ("thread-id", is_right("thread-id", Value::is_string)),
        ("category", is_right("category", Value::is_string)),
        (
            "mutable-content",
            is_right("mutable-content", |value| *value == 1),
        ),
        (
            "content-available",
            is_right("content-available", |value| *value == 1),
        ),
        (
            "interruption-level",
            is_right("interruption-level", |level| {
                ["passive", "active", "time-sensitive", "critical"]
                    .contains(&level.as_str().unwrap_or_default())
            }),
        ),
        (
            "relevance-score",
            is_right("relevance-score", Value::is_number),
        ),
    ];
    for (key, _) in wrong.iter().filter(|(_, is_right)| !is_right) {
        notes.push(format!("a wrong value of aps.{key}"));
    }
}
