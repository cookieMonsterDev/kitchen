//! Reads what the senders send. Each has a form of its own.

use std::{borrow::Cow, slice};

use percent_encoding::percent_decode_str;
use serde_json::Value;
use url::Url;

use crate::store::MAX_KEYS_OF_FILE;

/// The answer repeats the code, so a long one would take memory for as long as its sender does
/// not read. Azure sends a UUID.
const MAX_CODE_BYTES: usize = 100;

pub enum Message {
    /// The keys of stored files, as the sender writes them.
    Stored(Vec<String>),
    /// Event Grid wants this code back before it sends events.
    Validation(String),
    /// SNS sends events after this URL was opened.
    Subscription(Url),
}

/// Where the parts of an event are, as JSON pointers.
struct Form {
    kind: &'static str,
    /// How each kind starts that says that a file was stored.
    stored: &'static [&'static str],
    key: &'static str,
    /// The number of `/` before the key in the text at `key`.
    slashes_before_key: usize,
}

const FORMS: [Form; 9] = [
    // Amazon S3, Ceph, and others that follow S3
    Form {
        kind: "/eventName",
        stored: &["ObjectCreated:", "s3:ObjectCreated:"],
        key: "/s3/object/key",
        slashes_before_key: 0,
    },
    // The message of S3 when notifications are turned on
    Form {
        kind: "/Event",
        stored: &[],
        key: "",
        slashes_before_key: 0,
    },
    // Messages of SNS about the subscription itself
    Form {
        kind: "/Type",
        stored: &[],
        key: "",
        slashes_before_key: 0,
    },
    // Amazon EventBridge
    Form {
        kind: "/detail-type",
        stored: &["Object Created"],
        key: "/detail/object/key",
        slashes_before_key: 0,
    },
    // Cloudflare R2
    Form {
        kind: "/action",
        stored: &["PutObject", "CopyObject", "CompleteMultipartUpload"],
        key: "/object/key",
        slashes_before_key: 0,
    },
    // Backblaze B2
    Form {
        kind: "/eventType",
        stored: &["b2:ObjectCreated:"],
        key: "/objectName",
        slashes_before_key: 0,
    },
    // Google Cloud Storage through Pub/Sub
    Form {
        kind: "/message/attributes/eventType",
        stored: &["OBJECT_FINALIZE"],
        key: "/message/attributes/objectId",
        slashes_before_key: 0,
    },
    // Azure Event Grid: https://<account>.blob.core.windows.net/<container>/<key>
    Form {
        kind: "/eventType",
        stored: &["Microsoft.Storage.BlobCreated"],
        key: "/data/url",
        slashes_before_key: 4,
    },
    // SeaweedFS: /buckets/<bucket>/<key>
    Form {
        kind: "/event_type",
        stored: &["create", "update"],
        key: "/key",
        slashes_before_key: 3,
    },
];

impl Form {
    fn stored_key(&self, event: &Value) -> Option<String> {
        let kind = text(event, self.kind)?;
        if !self.stored.iter().any(|start| kind.starts_with(start)) {
            return None;
        }
        let mut parts = text(event, self.key)?.splitn(self.slashes_before_key + 1, '/');
        parts.nth(self.slashes_before_key).map(str::to_owned)
    }
}

/// Returns `None` for what no sender sends.
pub fn read(body: &[u8]) -> Option<Message> {
    let mut body: Value = serde_json::from_slice(body).ok()?;
    match text(&body, "/Type") {
        Some("SubscriptionConfirmation") => {
            let url = text(&body, "/SubscribeURL")?.parse().ok()?;
            return is_subscribe_url(&url).then_some(Message::Subscription(url));
        }
        Some("Notification") => body = serde_json::from_str(text(&body, "/Message")?).ok()?,
        _ => {}
    }
    if text(&body, "/0/eventType") == Some("Microsoft.EventGrid.SubscriptionValidationEvent") {
        let code = text(&body, "/0/data/validationCode")?;
        return (code.len() <= MAX_CODE_BYTES).then(|| Message::Validation(code.to_owned()));
    }

    let events = [&body, &body["Records"], &body["events"]]
        .into_iter()
        .find_map(Value::as_array)
        .map_or(slice::from_ref(&body), Vec::as_slice);
    let is_known = |event| FORMS.iter().any(|form| text(event, form.kind).is_some());
    if !events.iter().all(is_known) {
        return None;
    }
    let stored = events
        .iter()
        .filter_map(|event| FORMS.iter().find_map(|form| form.stored_key(event)));
    Some(Message::Stored(stored.collect()))
}

/// What a key in an event can stand for. S3 encodes it like a form and Azure as part of a URL,
/// others send it as it is, and not all document which. A wrong guess at worst starts a check
/// that finds no file.
pub fn possible_keys(key: &str) -> impl Iterator<Item = String> {
    let decode = |text: &str| {
        let decoded = percent_decode_str(text).decode_utf8();
        decoded.ok().map(Cow::into_owned)
    };
    // SeaweedFS keeps the files of a bucket with versioning at `<key>.versions/v_<version>`.
    let versioned = key.rsplit_once(".versions/v_");
    let keys: [_; MAX_KEYS_OF_FILE] = [
        Some(key.to_owned()),
        // Without these characters, decoding only repeats another key of this list.
        key.contains('%').then_some(key).and_then(decode),
        key.contains('+')
            .then(|| key.replace('+', " "))
            .and_then(|key| decode(&key)),
        versioned.map(|(key, _)| key.to_owned()),
    ];
    keys.into_iter()
        .flatten()
        // No upload has such a key, and PostgreSQL refuses to look for it.
        .filter(|key| !key.contains('\0'))
}

/// Only `sns.<region>.amazonaws.com`, or `.com.cn` in China. The event token does not make its
/// owner trusted enough to choose where a node sends requests.
fn is_subscribe_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let region = host
        .strip_suffix(".cn")
        .unwrap_or(host)
        .strip_prefix("sns.")
        .and_then(|host| host.strip_suffix(".amazonaws.com"));
    let is_region = |text: &str| {
        !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && region.is_some_and(is_region)
}

fn text<'a>(event: &'a Value, pointer: &str) -> Option<&'a str> {
    event.pointer(pointer)?.as_str()
}
