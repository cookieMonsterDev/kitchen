//! Builders for the unit tests of all modules.

use std::sync::Arc;

use crate::{
    message::{
        Address, Content, Device, Ended, Environment, Extras, FcmId, Message, Origin, Positions,
        Recipient, WebPushEncoding, decode_key,
    },
    model::{Lane, MessageId, Millis, Platform, ProviderKind, Status, Urgency, now},
    reason::Reason,
    story::Story,
};

/// The app of `Config::for_tests`.
pub const APP: &str = "shop";

/// `p256dh` and `auth` of the example in RFC 8291.
pub const WEB_PUSH_KEYS: (&str, &str) = (
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
    "BTBZMqHH6r4Tts7J_aSIgg",
);

/// The VAPID key of [`APP`], private and public. It is that of the server in the same example.
pub const VAPID_KEY: (&str, &str) = (
    "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw",
    "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
);

pub fn apns(token: &str) -> Address {
    Address::Apns {
        token: token.into(),
        environment: Environment::Production,
    }
}

pub fn fcm(token: &str) -> Address {
    Address::Fcm {
        id: token.into(),
        kind: FcmId::Token,
    }
}

pub fn web_push(endpoint: &str) -> Address {
    Address::WebPush {
        endpoint: endpoint.into(),
        origin: Origin::of(endpoint).unwrap(),
        p256dh: decode_key(Some(WEB_PUSH_KEYS.0)).unwrap(),
        auth: decode_key(Some(WEB_PUSH_KEYS.1)).unwrap(),
        vapid_key: Box::new(decode_key(Some(VAPID_KEY.1)).unwrap()),
        encoding: WebPushEncoding::Aes128gcm,
    }
}

/// A device on a platform of its provider.
pub fn device(user: &str, id: &str, address: Address) -> Device {
    Device {
        user: user.into(),
        id: id.into(),
        platform: match address.provider() {
            ProviderKind::Apns => Platform::Ios,
            ProviderKind::Fcm | ProviderKind::Hms => Platform::Android,
            ProviderKind::WebPush => Platform::Web,
            ProviderKind::Harmonyos => Platform::Harmonyos,
            ProviderKind::UbuntuTouch => Platform::UbuntuTouch,
            ProviderKind::Wns => Platform::Windows,
            ProviderKind::Socket => Platform::Linux,
        },
        address: Some(address),
        removed: None,
        language: None,
        time_zone: None,
        registered_at: 0,
        encryption: None,
        is_confirmed: true,
    }
}

pub fn user(name: &str) -> Recipient {
    Recipient {
        user: name.into(),
        device: None,
    }
}

pub fn user_device(name: &str, device: &str) -> Recipient {
    Recipient {
        device: Some(device.into()),
        ..user(name)
    }
}

/// A message of [`APP`] that expires in an hour. Tests change what they need before they share it.
pub fn message(recipients: impl IntoIterator<Item = Recipient>) -> Message {
    Message {
        id: MessageId::new(),
        app: APP.into(),
        lane: Lane::Direct,
        urgency: Urgency::Normal,
        category: None,
        replace_id: None,
        expires_at: now() + 3_600_000,
        recipients: recipients.into_iter().collect(),
        content: Content {
            title: Some("Your order".into()),
            text: Some("It is on its way.".into()),
            ..Content::default()
        },
        is_partial: false,
        story: Story::default(),
        traceparent: None,
        campaign: None,
        options: None,
        done: Positions::default(),
    }
}

pub fn urgent_message(recipients: impl IntoIterator<Item = Recipient>) -> Arc<Message> {
    Arc::new(Message {
        lane: Lane::Urgent,
        urgency: Urgency::Urgent,
        ..message(recipients)
    })
}

/// An update for the app of `ann`, which shows nothing.
pub fn silent_message() -> Message {
    let extras = Extras {
        is_silent: true,
        ..Extras::default()
    };
    Message {
        content: Content {
            extras: Some(Box::new(extras)),
            ..Content::default()
        },
        ..message([user("ann")])
    }
}

/// The end of a delivery after one try, or after none when the message was stopped.
pub fn ended(user: &str, device: &str, status: Status, reason: Option<Reason>) -> Ended {
    let finished_at: Millis = now();
    let is_sent = matches!(status, Status::Accepted | Status::Failed) && !device.is_empty();
    Ended {
        user: user.into(),
        device: device.into(),
        provider: (!device.is_empty()).then_some(ProviderKind::Apns),
        status,
        reason,
        tries: is_sent.into(),
        finished_at,
        took: is_sent.then_some(50),
        provider_id: None,
        story: Story::default(),
    }
}
