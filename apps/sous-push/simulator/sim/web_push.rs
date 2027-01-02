//! Push services for the web: those of Mozilla, Google, Apple and Microsoft, and small ones.

use std::{
    collections::HashSet,
    sync::{Mutex, PoisonError},
};

use aws_lc_rs::{
    aead::{AES_128_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    agreement::{ECDH_P256, UnparsedPublicKey, agree},
    hmac::{HMAC_SHA256, Key, sign},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use http::{
    HeaderMap, Method,
    header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE},
};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    Checked, Shared,
    behaviour::{Answer, hash_of},
    connection::Arrived,
    jwt::Jwt,
    subscription::{Keys, Subscription},
};

const MAX_BODY_BYTES: usize = 4096;
const SALT_BYTES: usize = 16;
const PUBLIC_KEY_BYTES: usize = 65;
const HEADER_BYTES: usize = SALT_BYTES + 4 + 1 + PUBLIC_KEY_BYTES;
const TAG_BYTES: usize = 16;
const LAST_RECORD: u8 = 2;

/// The longest time that all services accept.
const MAX_TTL_SECONDS: u64 = 2_419_200;
const MAX_TOPIC_CHARACTERS: usize = 32;
const MAX_TOKEN_SECONDS: i64 = 24 * 60 * 60;

const NOTIFICATION_KEYS: [&str; 15] = [
    "title",
    "navigate",
    "dir",
    "lang",
    "body",
    "tag",
    "image",
    "icon",
    "badge",
    "timestamp",
    "renotify",
    "silent",
    "requireInteraction",
    "data",
    "actions",
];

/// The company behind a push service, because each has its own errors.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Company {
    Mozilla,
    Google,
    Apple,
    Microsoft,
    Other,
}

impl Company {
    fn of(authority: &str) -> Self {
        let host = authority.split(':').next().unwrap_or_default();
        match host {
            "updates.push.services.mozilla.com" => Self::Mozilla,
            "fcm.googleapis.com" => Self::Google,
            host if host.ends_with(".push.apple.com") => Self::Apple,
            host if host.ends_with(".notify.windows.com") => Self::Microsoft,
            _ => Self::Other,
        }
    }
}

/// What can be wrong with a request. The names are those of Apple, which has the most.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Problem {
    MethodNotAllowed,
    BadPath,
    BadTtl,
    BadUrgency,
    BadWebPushTopic,
    BadWebPushRequest,
    BadAuthorizationHeader,
    BadJwtToken,
    BadVapidPublicKey,
    VapidPkHashMismatch,
    PayloadTooLarge,
}

impl Problem {
    fn status(self) -> u16 {
        match self {
            Self::MethodNotAllowed => 405,
            Self::BadPath => 404,
            Self::BadTtl
            | Self::BadUrgency
            | Self::BadWebPushTopic
            | Self::BadWebPushRequest
            | Self::BadAuthorizationHeader => 400,
            Self::BadJwtToken | Self::BadVapidPublicKey | Self::VapidPkHashMismatch => 403,
            Self::PayloadTooLarge => 413,
        }
    }

    /// The number of the error at Mozilla, and its status when it is another one.
    fn errno(self) -> (u16, u16) {
        match self {
            Self::BadPath => (404, 102),
            Self::PayloadTooLarge => (413, 104),
            Self::BadAuthorizationHeader
            | Self::BadJwtToken
            | Self::BadVapidPublicKey
            | Self::VapidPkHashMismatch => (401, 109),
            Self::BadWebPushRequest => (400, 110),
            Self::BadTtl => (400, 112),
            Self::BadWebPushTopic => (400, 113),
            Self::BadUrgency | Self::MethodNotAllowed => (self.status(), 999),
        }
    }

    fn answer(self, company: Company) -> Answer {
        match company {
            Company::Mozilla => {
                let (status, errno) = self.errno();
                mozilla_error(status, errno)
            }
            Company::Apple => {
                Answer::new(self.status()).json(&json!({ "reason": format!("{self:?}") }))
            }
            Company::Microsoft => {
                Answer::new(self.status()).header("x-wns-error-description", format!("{self:?}"))
            }
            Company::Google | Company::Other => Answer::new(self.status())
                .header("content-type", "text/plain")
                .body(format!("{self:?}")),
        }
    }
}

fn mozilla_error(status: u16, errno: u16) -> Answer {
    Answer::new(status).json(&json!({
        "code": status,
        "errno": errno,
        "error": http::StatusCode::from_u16(status).map(|status| status.canonical_reason()).ok(),
        "message": "The request did not work",
        "more_info": "http://autopush.readthedocs.io/en/latest/http.html#error-codes",
    }))
}

/// Finds keys and salts that were used twice.
#[derive(Default)]
pub struct Seen(Mutex<HashSet<u64>>);

impl Seen {
    fn is_new(&self, bytes: &[u8]) -> bool {
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        seen.insert(hash_of(bytes))
    }
}

pub(super) fn check(shared: &Shared, request: &Arrived) -> Checked {
    let company = Company::of(&request.authority);
    let mut checked = Checked::default();
    if let Err(problem) = check_request(shared, request, &mut checked) {
        checked.notes.push(format!("answered with {problem:?}"));
        checked.refused = Some(problem.answer(company));
    }
    checked
}

pub(super) fn accepted(request: &Arrived) -> Answer {
    let origin = format!("https://{}", request.authority);
    let id = uuid::Uuid::now_v7();
    let answer = Answer::new(201);
    match Company::of(&request.authority) {
        Company::Apple => answer.header("apns-id", id.to_string()),
        Company::Microsoft => answer.header("x-wns-status", "received"),
        Company::Mozilla | Company::Google | Company::Other => {
            let ttl = request.headers.get("ttl").and_then(|ttl| ttl.to_str().ok());
            answer
                .header("location", format!("{origin}/m/{id}"))
                .header("ttl", ttl.unwrap_or("0").to_owned())
        }
    }
}

pub(super) fn gone(request: &Arrived) -> Answer {
    match Company::of(&request.authority) {
        Company::Mozilla => mozilla_error(410, 103).header("cache-control", "max-age=86400"),
        Company::Apple => Answer::new(410).json(&json!({ "reason": "Unregistered" })),
        Company::Microsoft => {
            Answer::new(410).header("x-wns-error-description", "Channel URI expired.")
        }
        Company::Google | Company::Other => Answer::new(410),
    }
}

/// Encryption format negotiated by the request's `Content-Encoding` header.
enum Encoding {
    Aes128gcm,
    Aesgcm {
        salt: [u8; SALT_BYTES],
        public_key: [u8; PUBLIC_KEY_BYTES],
    },
}

fn check_request(shared: &Shared, request: &Arrived, checked: &mut Checked) -> Result<(), Problem> {
    if request.method != Method::POST {
        return Err(Problem::MethodNotAllowed);
    }
    let subscription = Subscription::of(&request.path).ok_or(Problem::BadPath)?;
    checked.device = subscription.device();
    let encoding = check_headers(&request.headers, &mut checked.notes)?;
    authorize(shared, request, subscription)?;
    if request.body.len() > MAX_BODY_BYTES {
        return Err(Problem::PayloadTooLarge);
    }
    let (text, salt, public_key) = match encoding {
        Encoding::Aes128gcm => {
            let (text, public_key) =
                decrypt(subscription.keys(), &subscription.auth(), &request.body)
                    .ok_or(Problem::BadWebPushRequest)?;
            let salt: [u8; SALT_BYTES] = request.body[..SALT_BYTES]
                .try_into()
                .map_err(|_| Problem::BadWebPushRequest)?;
            (text, salt, public_key)
        }
        Encoding::Aesgcm { salt, public_key } => {
            let text = decrypt_aesgcm(
                subscription.keys(),
                &subscription.auth(),
                &salt,
                &public_key,
                &request.body,
            )
            .ok_or(Problem::BadWebPushRequest)?;
            (text, salt, public_key)
        }
    };
    if !shared.web_push_keys.is_new(&salt) || !shared.web_push_keys.is_new(&public_key) {
        checked
            .notes
            .push("a salt or a key that was used before".to_owned());
    }
    checked.content = serde_json::from_slice(&text).unwrap_or_default();
    check_notification(&checked.content, &mut checked.notes);
    Ok(())
}

fn check_headers(headers: &HeaderMap, notes: &mut Vec<String>) -> Result<Encoding, Problem> {
    let only = |name: &str| {
        let mut values = headers.get_all(name).iter();
        let value = values
            .next()
            .map(|value| value.to_str().unwrap_or_default());
        (value, values.next().is_none())
    };
    let (ttl, is_only) = only("ttl");
    let ttl = ttl.filter(|ttl| is_only && ttl.bytes().all(|byte| byte.is_ascii_digit()));
    let ttl = ttl.and_then(|ttl| ttl.parse::<u64>().ok());
    let ttl = ttl.ok_or(Problem::BadTtl)?;
    if ttl > MAX_TTL_SECONDS {
        notes.push("a TTL that not all services accept".to_owned());
    }
    let (urgency, is_only) = only("urgency");
    let is_known =
        |urgency: &str| ["very-low", "low", "normal", "high"].contains(&urgency) && is_only;
    if !urgency.is_none_or(is_known) {
        return Err(Problem::BadUrgency);
    }
    let (topic, is_only) = only("topic");
    let is_topic = |topic: &str| {
        let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
        is_only
            && (1..=MAX_TOPIC_CHARACTERS).contains(&topic.len())
            && topic.bytes().all(is_allowed)
    };
    if !topic.is_none_or(is_topic) {
        return Err(Problem::BadWebPushTopic);
    }
    if headers
        .get(CONTENT_TYPE)
        .is_none_or(|kind| kind != "application/octet-stream")
    {
        notes.push("another content type than application/octet-stream".to_owned());
    }
    if !headers.contains_key(CONTENT_LENGTH) {
        notes.push("no content length, which WNS needs".to_owned());
    }
    match headers.get(CONTENT_ENCODING).and_then(|v| v.to_str().ok()) {
        Some("aes128gcm") => {
            if headers.contains_key("encryption") || headers.contains_key("crypto-key") {
                notes.push("a header of the old encryption".to_owned());
            }
            Ok(Encoding::Aes128gcm)
        }
        Some("aesgcm") => {
            let salt = parse_param::<SALT_BYTES>(headers, "encryption", "salt")
                .ok_or(Problem::BadWebPushRequest)?;
            let public_key = parse_param::<PUBLIC_KEY_BYTES>(headers, "crypto-key", "dh")
                .ok_or(Problem::BadWebPushRequest)?;
            Ok(Encoding::Aesgcm { salt, public_key })
        }
        _ => Err(Problem::BadWebPushRequest),
    }
}

/// Parses a `name=<base64url>` parameter from an `Encryption` or `Crypto-Key` header.
fn parse_param<const N: usize>(headers: &HeaderMap, header: &str, name: &str) -> Option<[u8; N]> {
    let raw = headers.get(header)?.to_str().ok()?;
    let value = raw
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))?;
    let bytes = BASE64_URL_SAFE_NO_PAD
        .decode(value.trim_end_matches('='))
        .ok()?;
    bytes.try_into().ok()
}

/// What a correct token says.
#[derive(Clone)]
pub(super) struct Signed {
    audience: String,
    end: i64,
    with_old_key: bool,
}

/// A browser takes only pushes with the key that it subscribed with.
fn authorize(
    shared: &Shared,
    request: &Arrived,
    subscription: Subscription,
) -> Result<(), Problem> {
    let value = request.headers.get(AUTHORIZATION);
    let value = value.and_then(|value| value.to_str().ok()?.strip_prefix("vapid "));
    let value = value.ok_or(Problem::BadAuthorizationHeader)?;
    let part = |name: &str| {
        let mut parts = value.split(',').map(str::trim);
        parts.find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
    };
    let (token, key) = part("t")
        .zip(part("k"))
        .ok_or(Problem::BadAuthorizationHeader)?;
    let has_old_key = subscription.has_old_vapid_key();
    if key != shared.vapid_public_keys[usize::from(has_old_key)] {
        return Err(match key.len() {
            87 => Problem::VapidPkHashMismatch,
            _ => Problem::BadVapidPublicKey,
        });
    }
    let claims = shared.vapid_tokens.get(token, || {
        let jwt = Jwt::read(token)?;
        let with_old_key = jwt.is_es256(shared.credentials.old_vapid_key.public_key_raw());
        let with_key = jwt.is_es256(shared.credentials.vapid_key.public_key_raw());
        let end = jwt.time("exp").filter(|_| with_key || with_old_key)?;
        let subject = jwt.claims["sub"].as_str()?;
        let is_address = subject.starts_with("mailto:") || subject.starts_with("https://");
        let audience = jwt.claims["aud"].as_str()?.to_owned();
        is_address.then_some(Signed {
            audience,
            end,
            with_old_key,
        })
    });
    let signed = claims.ok_or(Problem::BadJwtToken)?;
    let left = signed.end - Timestamp::now().as_second();
    let is_origin = signed.audience.strip_prefix("https://") == Some(&request.authority);
    if signed.with_old_key != has_old_key || !is_origin || !(1..=MAX_TOKEN_SECONDS).contains(&left)
    {
        return Err(Problem::BadJwtToken);
    }
    Ok(())
}

/// Decrypts a base64url (unpadded) RFC 8291 (`aes128gcm`) `sous_push.sealed` envelope.
pub fn decrypt_envelope(keys: &Keys, auth: &[u8], encoded: &str) -> Option<Vec<u8>> {
    let raw = BASE64_URL_SAFE_NO_PAD
        .decode(encoded.trim_end_matches('='))
        .ok()?;
    let (plain, _) = decrypt(keys, auth, &raw)?;
    Some(plain)
}

/// Returns the text and the public key that was made for the message.
pub fn decrypt(keys: &Keys, auth: &[u8], body: &[u8]) -> Option<(Vec<u8>, [u8; PUBLIC_KEY_BYTES])> {
    let (head, sealed) = body.split_at_checked(HEADER_BYTES)?;
    let (salt, head) = head.split_first_chunk::<SALT_BYTES>()?;
    let (record_bytes, head) = head.split_first_chunk::<4>()?;
    let (key_bytes, public_key) = head.split_first()?;
    let record_bytes = u32::from_be_bytes(*record_bytes) as usize;
    let is_one_record = sealed.len() > TAG_BYTES && sealed.len() < record_bytes;
    if usize::from(*key_bytes) != PUBLIC_KEY_BYTES || !is_one_record {
        return None;
    }

    let peer = UnparsedPublicKey::new(&ECDH_P256, public_key);
    let shared = agree(&keys.private, peer, (), |secret| Ok(secret.to_vec())).ok()?;
    let mac = |key: &[u8], parts: &[&[u8]]| sign(&Key::new(HMAC_SHA256, key), &parts.concat());
    let secret = mac(auth, &[&shared]);
    let input = mac(
        secret.as_ref(),
        &[b"WebPush: info\0", &keys.public, public_key, &[1]],
    );
    let secret = mac(salt, &[input.as_ref()]);
    let key = mac(secret.as_ref(), &[b"Content-Encoding: aes128gcm\0\x01"]);
    let nonce = mac(secret.as_ref(), &[b"Content-Encoding: nonce\0\x01"]);

    let key = UnboundKey::new(&AES_128_GCM, &key.as_ref()[..16]).ok()?;
    let nonce = Nonce::try_assume_unique_for_key(&nonce.as_ref()[..NONCE_LEN]).ok()?;
    let mut text = sealed.to_vec();
    let open = LessSafeKey::new(key).open_in_place(nonce, Aad::empty(), &mut text);
    let mut length = open.ok()?.len();
    while length > 0 && text[length - 1] == 0 {
        length -= 1;
    }
    if length == 0 || text[length - 1] != LAST_RECORD {
        return None;
    }
    text.truncate(length - 1);
    Some((text, public_key.try_into().ok()?))
}

/// Decrypts a draft-ietf-webpush-encryption-04 (`aesgcm`) body using the `salt` and `dh` public
/// key supplied in the `Encryption` and `Crypto-Key` headers.
pub fn decrypt_aesgcm(
    keys: &Keys,
    auth: &[u8],
    salt: &[u8; SALT_BYTES],
    public_key: &[u8; PUBLIC_KEY_BYTES],
    body: &[u8],
) -> Option<Vec<u8>> {
    if body.len() < 2 + TAG_BYTES {
        return None;
    }
    let peer = UnparsedPublicKey::new(&ECDH_P256, public_key);
    let shared = agree(&keys.private, peer, (), |secret| Ok(secret.to_vec())).ok()?;
    let mac = |key: &[u8], parts: &[&[u8]]| sign(&Key::new(HMAC_SHA256, key), &parts.concat());
    let prk_combine = mac(auth, &[&shared]);
    let ikm = mac(prk_combine.as_ref(), &[b"Content-Encoding: auth\0\x01"]);
    let context = [
        b"P-256\0\x00\x41".as_slice(),
        &keys.public,
        b"\x00\x41",
        public_key,
    ]
    .concat();
    let prk = mac(salt, &[ikm.as_ref()]);
    let cek = mac(
        prk.as_ref(),
        &[b"Content-Encoding: aesgcm\0", &context, &[1]],
    );
    let nonce = mac(
        prk.as_ref(),
        &[b"Content-Encoding: nonce\0", &context, &[1]],
    );

    let key = UnboundKey::new(&AES_128_GCM, &cek.as_ref()[..16]).ok()?;
    let nonce = Nonce::try_assume_unique_for_key(&nonce.as_ref()[..NONCE_LEN]).ok()?;
    let mut text = body.to_vec();
    let plain = LessSafeKey::new(key)
        .open_in_place(nonce, Aad::empty(), &mut text)
        .ok()?;
    if plain.len() < 2 {
        return None;
    }
    let pad_len = u16::from_be_bytes([plain[0], plain[1]]) as usize;
    if 2 + pad_len > plain.len() || !plain[2..2 + pad_len].iter().all(|&b| b == 0) {
        return None;
    }
    Some(plain[2 + pad_len..].to_vec())
}

/// The declarative format of the W3C, which Safari and Firefox show without a service worker.
fn check_notification(content: &Value, notes: &mut Vec<String>) {
    let is_text = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
    let notification = &content["notification"];
    if content["web_push"] != 8030 || !is_text(&notification["title"]) {
        notes.push("a content that is no declarative notification".to_owned());
        return;
    }
    let is_confirm = notification["data"]["sous_push"]["confirm"].is_string();
    let link = notification["navigate"].as_str().unwrap_or_default();
    if !(link.starts_with("https://") || is_confirm && notification.get("navigate").is_none()) {
        notes.push("a notification without an absolute link".to_owned());
    }
    let keys = notification.as_object().into_iter().flatten();
    for (key, _) in keys.filter(|(key, _)| !NOTIFICATION_KEYS.contains(&key.as_str())) {
        notes.push(format!("the unknown key notification.{key}"));
    }
    if let Some(image) = notification.get("image")
        && !image
            .as_str()
            .is_some_and(|url| url.starts_with("https://"))
    {
        notes.push("notification.image is not an https URL".to_owned());
    }
    if let Some(lang) = notification.get("lang")
        && !is_text(lang)
    {
        notes.push("notification.lang is empty".to_owned());
    }
    if let Some(actions) = notification.get("actions") {
        let valid = actions.as_array().is_some_and(|list| {
            !list.is_empty()
                && list.len() <= 3
                && list.iter().all(|action| {
                    is_text(&action["action"])
                        && is_text(&action["title"])
                        && action["navigate"]
                            .as_str()
                            .is_some_and(|url| url.starts_with("https://"))
                })
        });
        if !valid {
            notes.push("invalid declarative notification.actions".to_owned());
        }
    }
}
