//! End-to-end payload sealing: plaintext preparation, RFC 8291 per-device sealing, exact wire size
//! overhead accounting, and validation of backend-sealed passthrough payloads.

use std::{borrow::Cow, collections::BTreeMap, fmt};

use bytes::Bytes;
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::value::RawValue;

use crate::{
    api::error::ApiError,
    config::{App, EncryptionConfig, Feature, GroupingConfig},
    crypto::{encryption::DeviceKeys, envelope},
    message::{Content, Device},
    model::ProviderKind,
    providers::{
        Personal, Prepared,
        json::{push_field, push_name, push_number, push_string},
    },
    reason::{Reason, Refusal},
};

/// Maximum length of a device ID in `sealed`, matching `api::message_request::MAX_ID_BYTES`.
const MAX_DEVICE_ID_BYTES: usize = 256;

/// Result of evaluating Rule 14 (encryption) and sealing mode for one device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceSealing {
    /// Whether `Provider::prepare` must build a sealed outer payload (`Variant.is_sealed`).
    pub is_sealed: bool,
    /// Rule 14 failure reason (`EncryptionKeyMissing` or `SealedContentMissing`), if any.
    pub problem: Option<Reason>,
}

/// Evaluates Rule 14 and whether a delivery uses an encrypted/sealed envelope for `device`.
///
/// Used by both real sending (`Look::decide_device`) and preview so they cannot disagree.
pub fn device_sealing(
    content: &Content,
    provider: ProviderKind,
    device: &Device,
    encryption: Option<&EncryptionConfig>,
) -> DeviceSealing {
    if content.is_backend_sealed() {
        let has_blob = content
            .extras
            .as_deref()
            .is_some_and(|extras| extras.sealed.contains_key(&device.id));
        return if has_blob {
            DeviceSealing {
                is_sealed: true,
                problem: None,
            }
        } else {
            DeviceSealing {
                is_sealed: false,
                problem: Some(Reason::SealedContentMissing),
            }
        };
    }
    let Some(encryption) = encryption else {
        return DeviceSealing {
            is_sealed: false,
            problem: None,
        };
    };
    let is_encryptable = !content.is_silent()
        && !content.is_confirmation()
        && content
            .extras
            .as_deref()
            .is_none_or(|extras| extras.activity.is_none());
    if !is_encryptable {
        return DeviceSealing {
            is_sealed: false,
            problem: None,
        };
    }
    // Web Push (including UnifiedPush and KaiOS) is already encrypted on the wire by RFC 8291
    // or draft-04 `aesgcm`, so never double-encrypt it. WNS toasts cannot be encrypted (Rule 13
    // stops them when `required = true`, otherwise they go out unencrypted).
    if matches!(provider, ProviderKind::WebPush | ProviderKind::Wns) {
        return DeviceSealing {
            is_sealed: false,
            problem: None,
        };
    }
    if device.encryption.is_some() {
        DeviceSealing {
            is_sealed: true,
            problem: None,
        }
    } else if encryption.required {
        DeviceSealing {
            is_sealed: false,
            problem: Some(Reason::EncryptionKeyMissing),
        }
    } else {
        DeviceSealing {
            is_sealed: false,
            problem: None,
        }
    }
}

/// Maximum number of per-device entries in a backend-sealed `sealed` map (matches recipient limit).
pub const MAX_SEALED_ENTRIES: usize = 1000;

/// Upper bound on one opaque backend-sealed value before provider-specific payload limits run.
pub const MAX_SEALED_VALUE_BYTES: usize = 8192;

/// Validates the backend-sealed `sealed` map on a send request.
///
/// `sous-push` treats each value as an opaque string and never decodes, inspects or re-encrypts it;
/// provider size checks enforce the exact per-provider payload limit.
pub fn check(
    app: &App,
    what: &str,
    raw: &RawValue,
    has_plaintext_fields: bool,
    has_group: bool,
) -> Result<BTreeMap<Box<str>, Box<str>>, ApiError> {
    if !app.is_on(Feature::Encryption) {
        return Err(ApiError::feature_off(
            "encryption",
            &app.name,
            Feature::Encryption.setting(),
        ));
    }
    if what != "message" {
        return Err(ApiError::invalid_request(
            "sealed is only for messages, and not for campaigns",
        ));
    }
    if has_plaintext_fields {
        return Err(ApiError::invalid_request(
            "sealed cannot be combined with title, subtitle, text, template, data, link, image, \
             actions, sound, badge or silent",
        ));
    }
    if has_group {
        return Err(ApiError::invalid_request(
            "sealed cannot be combined with group",
        ));
    }
    let entries = serde_json::from_str::<SealedEntries>(raw.get())
        .map_err(|_| {
            ApiError::invalid_request(
                "sealed must be an object mapping device IDs to non-empty strings",
            )
        })?
        .0;
    if entries.is_empty() {
        return Err(ApiError::invalid_request(
            "sealed must contain at least one device entry",
        ));
    }
    let mut map = BTreeMap::new();
    for (device, blob) in entries {
        if device.is_empty()
            || device.len() > MAX_DEVICE_ID_BYTES
            || device.chars().any(char::is_control)
        {
            return Err(ApiError::invalid_request(format!(
                "sealed device ID must have 1 to {MAX_DEVICE_ID_BYTES} non-control bytes"
            )));
        }
        if blob.contains('\0') {
            return Err(ApiError::invalid_request(
                "sealed value must not contain NUL bytes",
            ));
        }
        if blob.is_empty() || blob.len() > MAX_SEALED_VALUE_BYTES {
            return Err(ApiError::invalid_request(format!(
                "each sealed value must have 1 to {MAX_SEALED_VALUE_BYTES} bytes"
            )));
        }
        if map
            .insert(device.into_boxed_str(), blob.into_boxed_str())
            .is_some()
        {
            return Err(ApiError::invalid_request("sealed has a device ID twice"));
        }
    }
    Ok(map)
}

/// Deserializes a JSON object `{ "<device_id>": "<opaque>" }` while stopping early above
/// [`MAX_SEALED_ENTRIES`].
struct SealedEntries(Vec<(String, String)>);

impl<'de> Deserialize<'de> for SealedEntries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SealedVisitor;

        impl<'de> Visitor<'de> for SealedVisitor {
            type Value = SealedEntries;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .write_str("sealed must be an object mapping device IDs to non-empty strings")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries =
                    Vec::with_capacity(map.size_hint().unwrap_or(0).min(MAX_SEALED_ENTRIES));
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if entries.len() >= MAX_SEALED_ENTRIES {
                        return Err(serde::de::Error::custom(format!(
                            "sealed can have at most {MAX_SEALED_ENTRIES} entries"
                        )));
                    }
                    entries.push((key, value));
                }
                Ok(SealedEntries(entries))
            }
        }

        deserializer.deserialize_map(SealedVisitor)
    }
}

/// Builds the plaintext JSON payload that is encrypted once per device for a server-sealed
/// notification. Every content field stays inside this JSON so third-party push relays never see
/// titles, bodies, links, images, actions, sounds, badges or custom data.
pub fn plaintext(content: &Content, language: Option<&str>, grouped_body: Option<&str>) -> Vec<u8> {
    let extras = content.extras.as_deref();
    let mut body = Vec::with_capacity(content.size() + 64);
    body.push(b'{');
    if let Some(grouped) = grouped_body {
        push_field(&mut body, "text", grouped);
    } else {
        let resolved = crate::templates::resolve_texts(content, language);
        if let Some(title) = resolved.title {
            push_field(&mut body, "title", title);
        }
        if let Some(subtitle) = resolved.subtitle {
            push_field(&mut body, "subtitle", subtitle);
        }
        if let Some(text) = resolved.text {
            push_field(&mut body, "text", text);
        }
        if let Some(image) = extras.and_then(|extras| extras.image.as_deref()) {
            push_field(&mut body, "image", image);
        }
        if let Some(actions) = extras
            .map(|extras| extras.actions.as_slice())
            .filter(|actions| !actions.is_empty())
        {
            push_name(&mut body, "actions");
            body.push(b'[');
            for (index, action) in actions.iter().enumerate() {
                if index > 0 {
                    body.push(b',');
                }
                body.push(b'{');
                push_field(&mut body, "id", &action.id);
                push_field(&mut body, "title", &action.title);
                if let Some(link) = action.link.as_deref() {
                    push_field(&mut body, "link", link);
                }
                body.push(b'}');
            }
            body.push(b']');
        }
    }
    if let Some(link) = content.link.as_deref() {
        push_field(&mut body, "link", link);
    }
    if let Some(sound) = extras.and_then(|extras| extras.sound.as_deref()) {
        push_field(&mut body, "sound", sound);
    }
    if let Some(badge) = extras.and_then(|extras| extras.badge) {
        push_number(&mut body, "badge", badge);
    }
    if let Some(data) = content.data.as_deref() {
        push_name(&mut body, "data");
        body.extend_from_slice(data.get().as_bytes());
    }
    body.push(b'}');
    body
}

/// Exact bytes added to `sous_push` by [`Personal::write`] for `,"sealed":"<value>"`.
///
/// When `is_escaped` is true (JSON object stored inside a JSON string, as in HMS `message.data`),
/// the 4 quotes around the field name and value each gain one backslash.
pub const fn sealed_field_len(encoded_value_len: usize, is_escaped: bool) -> usize {
    let framing = if is_escaped {
        br#",\"sealed\":\"\""#.len()
    } else {
        br#","sealed":"""#.len()
    };
    framing + encoded_value_len
}

/// Worst-case encoded byte length of any backend-sealed value in `content.extras.sealed`, including
/// JSON escaping (and double-escaping when `is_escaped` is true).
pub fn max_backend_sealed_len(content: &Content, is_escaped: bool) -> usize {
    let Some(extras) = content.extras.as_deref() else {
        return 0;
    };
    extras
        .sealed
        .values()
        .map(|blob| encoded_text_len(blob, is_escaped))
        .max()
        .unwrap_or(0)
}

/// Byte length of `text` as written by `Personal::write` (without surrounding quotes).
fn encoded_text_len(text: &str, is_escaped: bool) -> usize {
    if text.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\') {
        return text.len();
    }
    let mut quoted = Vec::with_capacity(text.len() + 8);
    push_string(&mut quoted, text);
    let inner = &quoted[1..quoted.len() - 1];
    if is_escaped {
        inner.len()
            + inner
                .iter()
                .filter(|&&byte| byte == b'"' || byte == b'\\')
                .count()
    } else {
        inner.len()
    }
}

/// Prepares the sealed part of a notification once per `(provider, variant)`:
///
/// - For backend-sealed messages, returns `(None, field_len)` sized for the largest opaque blob.
/// - For server-sealed messages, builds the plaintext JSON once, validates it against the RFC 8291
///   single-record limit, and returns `(Some(plain), field_len)` with exact base64url overhead.
pub fn prepare_sealed(
    content: &Content,
    language: Option<&str>,
    grouped_body: Option<&str>,
    is_escaped: bool,
) -> Result<(Option<Bytes>, usize), Refusal> {
    if content.is_backend_sealed() {
        let value_len = max_backend_sealed_len(content, is_escaped);
        return Ok((None, sealed_field_len(value_len, is_escaped)));
    }
    let plain = plaintext(content, language, grouped_body);
    if plain.len() > envelope::MAX_PLAIN_BYTES {
        return Err(Refusal {
            reason: Reason::PayloadTooLarge,
            size: Some((plain.len(), envelope::MAX_PLAIN_BYTES)),
        });
    }
    let value_len = envelope::sealed_len(plain.len());
    Ok((Some(plain.into()), sealed_field_len(value_len, is_escaped)))
}

/// Produces the per-device `sealed` value to splice into `sous_push`:
///
/// - Backend-sealed passthrough (`personal.sealed` is `Some`): returned unchanged without reading
///   or re-encrypting.
/// - Server-sealed (`prepared.sealed_plain` is `Some`): encrypted with the device's P-256 public
///   key and 16-byte auth secret via RFC 8291 (`aes128gcm`).
/// - Unsealed: returns `Ok(None)`.
pub fn seal_for_device<'a>(
    prepared: &Prepared,
    personal: &Personal<'a>,
    device: &Device,
) -> Result<Option<Cow<'a, str>>, Refusal> {
    if let Some(blob) = personal.sealed {
        return Ok(Some(Cow::Borrowed(blob)));
    }
    let Some(plain) = prepared.sealed_plain.as_deref() else {
        return Ok(None);
    };
    let Some(keys) = device.encryption.as_deref() else {
        return Err(Reason::EncryptionKeyMissing.into());
    };
    let sealed = envelope::seal(
        plain,
        &DeviceKeys {
            p256dh: &keys.p256dh,
            auth: &keys.auth,
        },
    )?;
    Ok(Some(Cow::Owned(sealed)))
}

/// Picks the canonical language tag for caching [`Prepared`] variants when sealing is active.
///
/// Matches the device's language against translations or grouping texts first, then against the
/// app's `encryption.neutral_text` table, so localized neutral text works even on plain messages
/// without keeping unbounded arbitrary language tags in the prepare cache.
pub fn match_language<'a>(
    device_language: Option<&str>,
    content: &'a Content,
    grouped: Option<u32>,
    grouping: Option<&'a GroupingConfig>,
    encryption: Option<&'a EncryptionConfig>,
    fallback: Option<&'a str>,
) -> Option<&'a str> {
    let content_match = if grouped.is_some() {
        grouping.and_then(|config| {
            crate::rules::grouping::match_language(&config.text, device_language, fallback)
        })
    } else {
        crate::templates::match_language(content, device_language)
    };
    let Some(encryption) = encryption else {
        return content_match;
    };
    let neutral_match = match_map(&encryption.neutral_text, device_language);
    match (content_match, neutral_match) {
        (Some(c), Some(n)) => {
            // Prefer the more specific tag when both matched (e.g. `de-CH` over `de`), else
            // prefer the content match so translations stay exact.
            if n.len() > c.len() { Some(n) } else { Some(c) }
        }
        (Some(c), None) => Some(c),
        (None, Some(n)) => Some(n),
        (None, None) => None,
    }
}

/// Resolves a language tag against a localized string map (`de-CH` -> `de` -> fallback -> `"en"` ->
/// first entry).
pub fn resolve_localized<'a>(
    texts: &'a BTreeMap<Box<str>, Box<str>>,
    language: Option<&str>,
    fallback: Option<&str>,
) -> Option<&'a str> {
    if let Some(matched) = match_map(texts, language) {
        return texts.get(matched).map(|text| &**text);
    }
    if let Some(fb) = fallback
        && let Some(text) = texts.get(fb)
    {
        return Some(text);
    }
    if let Some(text) = texts.get("en") {
        return Some(text);
    }
    texts.values().next().map(|text| &**text)
}

fn match_map<'a>(
    texts: &'a BTreeMap<Box<str>, Box<str>>,
    language: Option<&str>,
) -> Option<&'a str> {
    let requested = language?;
    if let Some((key, _)) = texts.get_key_value(requested) {
        return Some(key);
    }
    if let Some((key, _)) = texts
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(requested))
    {
        return Some(key);
    }
    let primary = requested.split('-').next()?;
    if primary != requested {
        if let Some((key, _)) = texts.get_key_value(primary) {
            return Some(key);
        }
        if let Some((key, _)) = texts
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(primary))
        {
            return Some(key);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use http::HeaderMap;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        crypto::{encryption::testing::device_key, envelope::testing::unseal},
        message::{Action, Extras, Keys, decode_key},
        model::MessageId,
        testing::{APP, WEB_PUSH_KEYS, apns, device},
    };

    fn encrypted_app() -> App {
        App {
            encryption: Some(EncryptionConfig {
                neutral_text: BTreeMap::from([
                    ("en".into(), "You have a new message".into()),
                    ("de".into(), "Neue Nachricht".into()),
                ]),
                required: false,
            }),
            ..App::for_tests(APP)
        }
    }

    fn device_with_keys() -> Device {
        let mut dev = device("ann", "phone", apns("aabb"));
        dev.encryption = Some(Box::new(Keys {
            p256dh: decode_key(Some(WEB_PUSH_KEYS.0)).unwrap(),
            auth: decode_key(Some(WEB_PUSH_KEYS.1)).unwrap(),
        }));
        dev
    }

    #[test]
    fn check_rejects_feature_off_campaigns_and_invalid_inputs() {
        let plain_app = App::for_tests(APP);
        let raw = RawValue::from_string(r#"{"phone":"opaque"}"#.into()).unwrap();
        let off = check(&plain_app, "message", &raw, false, false).unwrap_err();
        assert_eq!((off.status(), off.code()), (409, "feature_off"));
        assert!(off.message().contains("encryption"), "{off:?}");

        let app = encrypted_app();
        let campaign = check(&app, "campaign", &raw, false, false).unwrap_err();
        assert_eq!(campaign.status(), 422);

        let conflict = check(&app, "message", &raw, true, false).unwrap_err();
        assert_eq!(conflict.status(), 422);

        let grouped = check(&app, "message", &raw, false, true).unwrap_err();
        assert_eq!(grouped.status(), 422);

        for bad in [
            "{}",
            "[]",
            r#"{"phone":123}"#,
            r#"{"phone":""}"#,
            r#"{"":"abc"}"#,
            r#"{"phone":"a\u0000b"}"#,
            r#"{"phone":"a","phone":"b"}"#,
        ] {
            let raw = RawValue::from_string(bad.into()).unwrap();
            assert_eq!(
                check(&app, "message", &raw, false, false)
                    .unwrap_err()
                    .status(),
                422,
                "{bad}"
            );
        }

        let valid = check(&app, "message", &raw, false, false).unwrap();
        assert_eq!(valid.get("phone").map(|s| &**s), Some("opaque"));
    }

    #[test]
    fn plaintext_serializes_all_content_fields_and_grouped_summary() {
        let content = Content {
            title: Some("Order shipped".into()),
            subtitle: Some("#1042".into()),
            text: Some("Arriving tomorrow".into()),
            link: Some("https://shop.example/orders/1042".into()),
            data: Some(RawValue::from_string(r#"{"order":"1042"}"#.into()).unwrap()),
            extras: Some(Box::new(Extras {
                image: Some("https://cdn.shop.example/box.png".into()),
                sound: Some("chime.caf".into()),
                badge: Some(3),
                actions: vec![Action {
                    id: "track".into(),
                    title: "Track".into(),
                    link: Some("https://shop.example/track/1042".into()),
                }],
                ..Extras::default()
            })),
        };
        let plain = plaintext(&content, None, None);
        let parsed: Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(
            parsed,
            json!({
                "title": "Order shipped",
                "subtitle": "#1042",
                "text": "Arriving tomorrow",
                "image": "https://cdn.shop.example/box.png",
                "actions": [{ "id": "track", "title": "Track", "link": "https://shop.example/track/1042" }],
                "link": "https://shop.example/orders/1042",
                "sound": "chime.caf",
                "badge": 3,
                "data": { "order": "1042" },
            })
        );

        let grouped = plaintext(&content, None, Some("5 new messages"));
        let parsed: Value = serde_json::from_slice(&grouped).unwrap();
        assert_eq!(
            parsed,
            json!({
                "text": "5 new messages",
                "link": "https://shop.example/orders/1042",
                "sound": "chime.caf",
                "badge": 3,
                "data": { "order": "1042" },
            })
        );
    }

    #[test]
    fn prepare_and_seal_for_device_handles_server_sealed_and_backend_passthrough() {
        let content = Content {
            title: Some("Private".into()),
            text: Some("Sensitive body".into()),
            ..Content::default()
        };
        let (sealed_plain, field_len) = prepare_sealed(&content, None, None, false).unwrap();
        let plain = sealed_plain.clone().unwrap();
        let prepared = Prepared {
            id: MessageId::new(),
            expires_at: 0,
            body: Bytes::from_static(br#"{"id":"1"}"#),
            insert_at: 9,
            headers: HeaderMap::new(),
            size: 10 + field_len,
            limit: 4096,
            sealed_plain,
        };
        let dev = device_with_keys();
        let blob = seal_for_device(&prepared, &Personal::default(), &dev)
            .unwrap()
            .unwrap();
        let written = Personal {
            sealed: Some(&blob),
            ..Personal::default()
        }
        .write(&prepared.body, prepared.insert_at, false);
        assert_eq!(written.len(), prepared.size);
        let auth = decode_key(Some(WEB_PUSH_KEYS.1)).unwrap();
        assert_eq!(unseal(&blob, &device_key(), &auth), Some(plain.to_vec()));

        // Missing key fails with EncryptionKeyMissing.
        let bare_dev = device("ann", "old", apns("aabb"));
        assert_eq!(
            seal_for_device(&prepared, &Personal::default(), &bare_dev).unwrap_err(),
            Reason::EncryptionKeyMissing.into()
        );

        // Backend-sealed passthrough passes unchanged even without a device key.
        let passthrough = Personal {
            sealed: Some("backend-opaque-ciphertext"),
            ..Personal::default()
        };
        let out = seal_for_device(&prepared, &passthrough, &bare_dev)
            .unwrap()
            .unwrap();
        assert_eq!(&*out, "backend-opaque-ciphertext");
    }

    #[test]
    fn device_sealing_enforces_required_passthrough_and_no_double_encryption() {
        let plain = Content {
            title: Some("Hi".into()),
            text: Some("Body".into()),
            ..Content::default()
        };
        let opt_cfg = EncryptionConfig {
            neutral_text: BTreeMap::from([("en".into(), "New message".into())]),
            required: false,
        };
        let req_cfg = EncryptionConfig {
            required: true,
            ..opt_cfg.clone()
        };
        let keyed = device_with_keys();
        let bare = device("ann", "old", apns("aabb"));

        // Feature off: never sealed.
        assert_eq!(
            device_sealing(&plain, ProviderKind::Apns, &keyed, None),
            DeviceSealing {
                is_sealed: false,
                problem: None
            }
        );
        // Keyed device: sealed on APNs, never double-encrypted on WebPush or Wns.
        assert_eq!(
            device_sealing(&plain, ProviderKind::Apns, &keyed, Some(&opt_cfg)),
            DeviceSealing {
                is_sealed: true,
                problem: None
            }
        );
        assert_eq!(
            device_sealing(&plain, ProviderKind::WebPush, &keyed, Some(&req_cfg)),
            DeviceSealing {
                is_sealed: false,
                problem: None
            }
        );
        assert_eq!(
            device_sealing(&plain, ProviderKind::Wns, &keyed, Some(&opt_cfg)),
            DeviceSealing {
                is_sealed: false,
                problem: None
            }
        );
        // Bare device: unencrypted when required = false, EncryptionKeyMissing when required = true.
        assert_eq!(
            device_sealing(&plain, ProviderKind::Apns, &bare, Some(&opt_cfg)),
            DeviceSealing {
                is_sealed: false,
                problem: None
            }
        );
        assert_eq!(
            device_sealing(&plain, ProviderKind::Apns, &bare, Some(&req_cfg)),
            DeviceSealing {
                is_sealed: false,
                problem: Some(Reason::EncryptionKeyMissing)
            }
        );
        // Backend-sealed: sealed for matching device ID, SealedContentMissing for others.
        let backend = Content {
            extras: Some(Box::new(Extras {
                sealed: BTreeMap::from([("phone".into(), "opaque".into())]),
                ..Extras::default()
            })),
            ..Content::default()
        };
        assert_eq!(
            device_sealing(&backend, ProviderKind::Apns, &keyed, Some(&req_cfg)),
            DeviceSealing {
                is_sealed: true,
                problem: None
            }
        );
        assert_eq!(
            device_sealing(&backend, ProviderKind::Apns, &bare, Some(&req_cfg)),
            DeviceSealing {
                is_sealed: false,
                problem: Some(Reason::SealedContentMissing)
            }
        );
    }
}
