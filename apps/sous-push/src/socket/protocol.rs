//! Wire frames and [`Provider`] implementation for the direct WebSocket transport.

use std::time::Duration;

use bytes::Bytes;
use http::{
    HeaderMap, HeaderValue, StatusCode,
    header::CONTENT_TYPE,
    uri::{Authority, PathAndQuery},
};
use serde::Deserialize;

use crate::{
    config::App,
    message::{Address, Content, Device},
    model::{MessageId, Millis, ProviderKind},
    providers::{
        About, Access, Backoff, GroupedText, Needed, NeutralText, Outcome, Personal, Prepared,
        Provider, Scope, TargetKey, Variant, check_limit,
        json::{push_bool, push_field, push_name, push_number},
        push_sous_push,
    },
    reason::{Reason, Refusal},
    transport::{Alpn, Answer, ConnectionLimits, PushRequest, Target},
};

/// Maximum serialized JSON notification frame sent over a direct WebSocket (64 KiB).
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

/// Sentinel HTTP status returned internally by the socket target worker when a device is not
/// currently connected on this node.
pub const STATUS_OFFLINE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

/// Direct WebSocket provider for one app.
pub struct SocketProvider {
    grouped_text: GroupedText,
    neutral_text: NeutralText,
    needed: Needed,
    target: Target,
}

impl SocketProvider {
    pub fn new(app: &App) -> Self {
        Self {
            grouped_text: GroupedText::from_app(app),
            neutral_text: NeutralText::from_app(app),
            needed: Needed::of(app),
            target: Target {
                key: TargetKey {
                    app: app.name.clone(),
                    provider: ProviderKind::Socket,
                    scope: "".into(),
                },
                authority: Authority::from_static("socket.local"),
                alpn: Alpn::Http1,
                is_from_device: false,
                is_known_server: false,
                limits: ConnectionLimits {
                    max_connections: 1,
                    starts_with_one: false,
                },
            },
        }
    }
}

impl Provider for SocketProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Socket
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
        let (buf, insert_at, sealed_plain, sealed_len) = if variant.is_sealed && !is_silent {
            let (plain, field_len) =
                crate::sealing::prepare_sealed(content, language, grouped_body.as_deref(), false)?;
            let neutral = self.neutral_text.text(language);
            let mut buf = Vec::with_capacity(neutral.len() + 200);
            buf.push(b'{');
            push_field(&mut buf, "id", &about.id.to_string());
            push_field(&mut buf, "replace_id", &about.replace_id.text());
            push_field(&mut buf, "urgency", about.urgency.name());
            if let Some(category) = about.category {
                push_field(&mut buf, "category", category);
            }
            push_field(&mut buf, "neutral", neutral);
            push_name(&mut buf, "sous_push");
            let insert_at = push_sous_push(&mut buf, about.id, None, None, false, false, false);
            buf.push(b'}');
            (buf, insert_at, plain, field_len)
        } else {
            let (title, subtitle, text) = if let Some(grouped) = grouped_body.as_deref() {
                (content.title.as_deref(), None, Some(grouped))
            } else if let Some(translated) =
                language.and_then(|lang| extras.and_then(|extras| extras.translations.get(lang)))
            {
                (
                    translated.title.as_deref().or(content.title.as_deref()),
                    translated
                        .subtitle
                        .as_deref()
                        .or(content.subtitle.as_deref()),
                    translated.text.as_deref().or(content.text.as_deref()),
                )
            } else {
                (
                    content.title.as_deref(),
                    content.subtitle.as_deref(),
                    content.text.as_deref(),
                )
            };

            let mut buf = Vec::with_capacity(256);
            buf.push(b'{');
            push_field(&mut buf, "id", &about.id.to_string());
            push_field(&mut buf, "replace_id", &about.replace_id.text());
            push_field(&mut buf, "urgency", about.urgency.name());
            if let Some(category) = about.category {
                push_field(&mut buf, "category", category);
            }
            if let Some(title) = title {
                push_field(&mut buf, "title", title);
            }
            if let Some(subtitle) = subtitle {
                push_field(&mut buf, "subtitle", subtitle);
            }
            if let Some(text) = text {
                push_field(&mut buf, "text", text);
            }
            if let Some(link) = content.link.as_deref() {
                push_field(&mut buf, "link", link);
            }
            if let Some(extras) = extras {
                if let Some(image) = extras.image.as_deref() {
                    push_field(&mut buf, "image", image);
                }
                if !extras.actions.is_empty() {
                    push_name(&mut buf, "actions");
                    buf.push(b'[');
                    for (index, action) in extras.actions.iter().enumerate() {
                        if index > 0 {
                            buf.push(b',');
                        }
                        buf.push(b'{');
                        push_field(&mut buf, "id", &action.id);
                        push_field(&mut buf, "title", &action.title);
                        if let Some(link) = action.link.as_deref() {
                            push_field(&mut buf, "link", link);
                        }
                        buf.push(b'}');
                    }
                    buf.push(b']');
                }
                if let Some(sound) = extras.sound.as_deref() {
                    push_field(&mut buf, "sound", sound);
                }
                if let Some(badge) = extras.badge {
                    push_number(&mut buf, "badge", badge);
                }
                if extras.is_silent {
                    push_bool(&mut buf, "silent", true);
                }
            }
            if let Some(data) = content.data.as_deref() {
                push_name(&mut buf, "data");
                buf.extend_from_slice(data.get().as_bytes());
            }
            push_name(&mut buf, "sous_push");
            let insert_at = push_sous_push(
                &mut buf,
                about.id,
                content.link.as_deref(),
                extras,
                false,
                false,
                true,
            );
            buf.push(b'}');
            (buf, insert_at, None, 0)
        };

        let size = buf.len() + self.needed.token_len + sealed_len;
        check_limit(size, MAX_PAYLOAD_BYTES)?;

        let headers = [(CONTENT_TYPE, HeaderValue::from_static("application/json"))]
            .into_iter()
            .collect();
        Ok(Prepared {
            id: about.id,
            expires_at: about.expires_at,
            body: buf.into(),
            insert_at,
            headers,
            size,
            limit: MAX_PAYLOAD_BYTES,
            sealed_plain,
        })
    }

    fn request(
        &self,
        prepared: &Prepared,
        personal: &Personal<'_>,
        device: &Device,
        _: &Access,
        _: Millis,
    ) -> Result<PushRequest, Refusal> {
        let Some(Address::Socket) = device.address.as_ref() else {
            return Err(Reason::ProviderNotConfigured.into());
        };
        let sealed = crate::sealing::seal_for_device(prepared, personal, device)?;
        let personal = Personal {
            sealed: sealed.as_deref(),
            ..*personal
        };
        let body = personal.write(&prepared.body, prepared.insert_at, false);
        Ok(PushRequest {
            path: PathAndQuery::from_static("/"),
            headers: HeaderMap::new(),
            body,
        })
    }

    fn outcome(&self, answer: &Answer, _: &Device, _: Option<Millis>, _: Millis) -> Outcome {
        match answer.status {
            StatusCode::OK => Outcome::Accepted { provider_id: None },
            STATUS_OFFLINE => Outcome::Later {
                wait: Backoff::doubling(Duration::from_secs(1)),
                reason: Reason::DeviceOffline,
                scope: Scope::Delivery,
                answer: None,
            },
            _ => Outcome::Failed {
                reason: Reason::InternalError,
                answer: None,
                counts_as_invalid: false,
            },
        }
    }

    fn target(&self, device: &Device) -> Result<TargetKey, Refusal> {
        match device.address.as_ref() {
            Some(Address::Socket) => Ok(self.target.key.clone()),
            _ => Err(Reason::ProviderNotConfigured.into()),
        }
    }

    fn connection_to(&self, _: &TargetKey) -> Target {
        self.target.clone()
    }
}

/// Client acknowledgement frame: `{"received": "msg_..."}`. Unknown extra fields are ignored for
/// forward compatibility.
#[derive(Deserialize)]
struct ClientAck<'a> {
    received: &'a str,
}

/// Parses a client acknowledgement frame and returns the acknowledged [`MessageId`], if valid.
pub fn parse_ack(text: &str) -> Option<MessageId> {
    let ack: ClientAck<'_> = serde_json::from_str(text).ok()?;
    ack.received.parse().ok()
}

/// Computes the `due_at` timestamp for a `device_offline` wait: one second before `ends_at`, so
/// [`crate::decision::decide_wait`] stores a wait instead of expiring immediately. When already at
/// or past `ends_at - 1s`, returns `ends_at` so `decide_wait` expires the delivery cleanly instead
/// of spinning.
pub fn offline_due_at(ends_at: Millis, now: Millis) -> Millis {
    let target = ends_at.saturating_sub(1_000);
    if target > now { target } else { ends_at }
}

/// Internal synthetic answer used by the socket worker to report receipt confirmation to
/// [`crate::dispatch::TargetWork::done`].
pub fn accepted_answer() -> Answer {
    Answer {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::new(),
    }
}

/// Internal synthetic answer used by the socket worker when a device is offline on this node.
pub fn offline_answer() -> Answer {
    Answer {
        status: STATUS_OFFLINE,
        headers: HeaderMap::new(),
        body: Bytes::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json, value::RawValue};

    use super::*;
    use crate::{
        config::DirectConfig,
        message::{Action, Extras, Texts},
        model::{Platform, ReplaceId, Urgency},
        testing::{APP, device},
    };

    fn direct_app() -> App {
        let mut app = App::bare(APP);
        app.direct = Some(DirectConfig {
            ping: Duration::from_secs(60),
        });
        app
    }

    fn about(id: MessageId) -> About<'static> {
        About {
            id,
            replace_id: ReplaceId::of(&APP.into(), "chat-42"),
            urgency: Urgency::Urgent,
            category: Some("messages"),
            expires_at: id.created_at() + 60_000,
        }
    }

    #[test]
    fn serializes_notification_frame_with_rich_fields_and_personal_parts() {
        let app = direct_app();
        let provider = SocketProvider::new(&app);
        let id = MessageId::new();
        let clear_id = ReplaceId::of(&APP.into(), "old-thread");
        let content = Content {
            title: Some("New reply".into()),
            subtitle: Some("Alice".into()),
            text: Some("See you at 5".into()),
            link: Some("https://chat.example/42".into()),
            data: Some(RawValue::from_string(r#"{"room":"42"}"#.into()).unwrap()),
            extras: Some(Box::new(Extras {
                image: Some("https://cdn.example/img.png".into()),
                actions: vec![Action {
                    id: "reply".into(),
                    title: "Reply".into(),
                    link: Some("https://chat.example/42/reply".into()),
                }],
                sound: Some("ping".into()),
                badge: Some(4),
                ..Extras::default()
            })),
        };

        let prepared = provider
            .prepare(&content, &about(id), Variant::plain(Platform::Linux))
            .unwrap();
        let dev = device("ann", "linux-1", Address::Socket);
        let personal = Personal {
            track: Some("trk_token_example"),
            clears: &[clear_id],
            activity_token: None,
            sealed: None,
        };
        let req = provider
            .request(
                &prepared,
                &personal,
                &dev,
                &crate::providers::testing::access(),
                id.created_at(),
            )
            .unwrap();
        let frame: Value = serde_json::from_slice(&req.body).unwrap();

        assert_eq!(frame["id"], id.to_string());
        assert_eq!(frame["replace_id"], about(id).replace_id.text());
        assert_eq!(frame["urgency"], "urgent");
        assert_eq!(frame["category"], "messages");
        assert_eq!(frame["title"], "New reply");
        assert_eq!(frame["subtitle"], "Alice");
        assert_eq!(frame["text"], "See you at 5");
        assert_eq!(frame["link"], "https://chat.example/42");
        assert_eq!(frame["image"], "https://cdn.example/img.png");
        assert_eq!(frame["sound"], "ping");
        assert_eq!(frame["badge"], 4);
        assert_eq!(frame["actions"][0]["id"], "reply");
        assert_eq!(frame["data"], json!({ "room": "42" }));
        assert_eq!(frame["sous_push"]["id"], id.to_string());
        assert_eq!(frame["sous_push"]["token"], "trk_token_example");
        assert_eq!(frame["sous_push"]["clear"], json!([clear_id.text()]));
    }

    #[test]
    fn uses_translation_and_rejects_oversized_frames() {
        let app = direct_app();
        let provider = SocketProvider::new(&app);
        let id = MessageId::new();
        let mut translations = BTreeMap::new();
        translations.insert(
            Box::from("de"),
            Texts {
                title: Some("Hallo".into()),
                subtitle: None,
                text: Some("Welt".into()),
            },
        );
        let content = Content {
            title: Some("Hello".into()),
            text: Some("World".into()),
            extras: Some(Box::new(Extras {
                translations,
                fallback_language: Some("en".into()),
                ..Extras::default()
            })),
            ..Content::default()
        };
        let variant = Variant {
            platform: Platform::Linux,
            language: Some("de".into()),
            grouped: None,
            is_sealed: false,
        };
        let prepared = provider.prepare(&content, &about(id), variant).unwrap();
        let frame: Value = serde_json::from_slice(&prepared.body).unwrap();
        assert_eq!(frame["title"], "Hallo");
        assert_eq!(frame["text"], "Welt");

        let huge = Content {
            text: Some("x".repeat(MAX_PAYLOAD_BYTES).into()),
            ..Content::default()
        };
        let err = provider
            .prepare(&huge, &about(id), Variant::plain(Platform::Linux))
            .err()
            .expect("oversized payload must be refused");
        assert_eq!(err.reason, Reason::PayloadTooLarge);
    }

    #[test]
    fn parses_valid_acks_and_ignores_invalid_frames() {
        let id = MessageId::new();
        let valid = format!(r#"{{"received":"{id}"}}"#);
        assert_eq!(parse_ack(&valid), Some(id));

        let with_extra = format!(r#"{{"received":"{id}","extra":1}}"#);
        assert_eq!(parse_ack(&with_extra), Some(id));

        for invalid in [
            "",
            "{}",
            r#"{"received":""}"#,
            r#"{"received":"not-an-id"}"#,
            r#"{"received":"cmp_01950000000070008000000000000001"}"#,
            "not json",
        ] {
            assert_eq!(parse_ack(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn offline_due_at_waits_until_one_second_before_expiry() {
        let now = 1_800_000_000_000;
        // Normal future expiry: due 1s before expiry.
        assert_eq!(offline_due_at(now + 60_000, now), now + 59_000);
        // Exactly 1s left: returns ends_at so decide_wait expires instead of spinning.
        assert_eq!(offline_due_at(now + 1_000, now), now + 1_000);
        // Less than 1s left: returns ends_at.
        assert_eq!(offline_due_at(now + 500, now), now + 500);
        // Already expired: returns ends_at.
        assert_eq!(offline_due_at(now - 100, now), now - 100);
    }

    #[test]
    fn seals_socket_frame_with_rfc8291_and_hides_plaintext() {
        use crate::{
            config::EncryptionConfig,
            crypto::{encryption::testing::device_key, envelope::testing::unseal},
            message::{Keys, decode_key},
            testing::WEB_PUSH_KEYS,
        };

        let mut app = direct_app();
        app.encryption = Some(EncryptionConfig {
            neutral_text: BTreeMap::from([("en".into(), "Encrypted direct alert".into())]),
            required: true,
        });
        let provider = SocketProvider::new(&app);
        let id = MessageId::new();
        let msg = Content {
            title: Some("Top secret".into()),
            text: Some("Socket confidential text".into()),
            ..Content::default()
        };
        let prepared = provider
            .prepare(
                &msg,
                &about(id),
                Variant {
                    platform: Platform::Linux,
                    language: None,
                    grouped: None,
                    is_sealed: true,
                },
            )
            .unwrap();
        let mut dev = device("ann", "linux-1", Address::Socket);
        let auth = decode_key(Some(WEB_PUSH_KEYS.1)).unwrap();
        dev.encryption = Some(Box::new(Keys {
            p256dh: decode_key(Some(WEB_PUSH_KEYS.0)).unwrap(),
            auth,
        }));
        let req = provider
            .request(
                &prepared,
                &Personal::default(),
                &dev,
                &crate::providers::testing::access(),
                id.created_at(),
            )
            .unwrap();
        assert!(!String::from_utf8_lossy(&req.body).contains("Socket confidential text"));
        let frame: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(frame["neutral"], "Encrypted direct alert");
        assert!(frame.get("title").is_none());
        assert!(frame.get("text").is_none());
        let decrypted = unseal(
            frame["sous_push"]["sealed"].as_str().unwrap(),
            &device_key(),
            &auth,
        )
        .unwrap();
        let plain: Value = serde_json::from_slice(&decrypted).unwrap();
        assert_eq!(plain["title"], "Top secret");
        assert_eq!(plain["text"], "Socket confidential text");
    }
}
