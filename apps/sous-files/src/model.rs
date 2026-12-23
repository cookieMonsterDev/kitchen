//! The records that the modules share. `GLOSSARY.md` defines the terms.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// An enum stored and sent as text.
macro_rules! text_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl std::str::FromStr for $name {
            type Err = String;

            fn from_str(text: &str) -> Result<Self, String> {
                match text {
                    $($text => Ok(Self::$variant),)+
                    _ => Err(format!("unknown {} {text:?}", stringify!($name))),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }
    };
}

text_enum!(UploadStatus {
    Pending => "pending",
    Completed => "completed",
    Rejected => "rejected",
    Expired => "expired",
});

text_enum!(EventType {
    UploadCompleted => "upload.completed",
    UploadRejected => "upload.rejected",
    UploadExpired => "upload.expired",
    FileReady => "file.ready",
});

text_enum!(EventStatus {
    Pending => "pending",
    Delivered => "delivered",
    Failed => "failed",
});

pub type Metadata = Map<String, Value>;

/// What a client asked for, after validation.
#[derive(Clone, Debug)]
pub struct NewUpload {
    pub id: String,
    pub api_key_id: String,
    pub idempotency_key: String,
    /// Identifies the request body, to tell a repeated request from a different one.
    pub request_hash: String,
    pub bucket: String,
    pub key: String,
    pub content_type: String,
    pub size: u64,
    /// Base64, as S3 sends it.
    pub checksum_sha256: Option<String>,
    pub owner: String,
    pub external_id: Option<String>,
    pub metadata: Metadata,
    pub traceparent: Option<String>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    /// End of the grace period.
    pub checks_end_at: Timestamp,
    pub first_check_at: Timestamp,
}

#[derive(Clone, Debug)]
pub struct Upload {
    pub id: String,
    pub bucket: String,
    pub key: String,
    pub content_type: String,
    pub size: u64,
    pub checksum_sha256: Option<String>,
    pub owner: String,
    pub external_id: Option<String>,
    pub metadata: Metadata,
    pub traceparent: Option<String>,
    pub status: UploadStatus,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub checks_end_at: Timestamp,
    /// Checks started since the bucket last gave an answer.
    pub tries: u32,
    pub file: Option<File>,
    pub rejection: Option<Rejection>,
    pub finished_at: Option<Timestamp>,
}

/// A verified file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub size: u64,
    pub content_type: String,
    pub checksum_sha256: Option<String>,
    pub version: FileVersion,
}

/// The provider's identity of the exact bytes that were verified.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileVersion {
    /// With its quotes, as the provider sent it.
    pub etag: String,
    pub version_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rejection {
    pub code: String,
    pub message: String,
}

/// An event as it is recorded; `payload` is the exact webhook body.
#[derive(Clone, Debug)]
pub struct NewEvent {
    pub id: String,
    pub kind: EventType,
    pub payload: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub id: String,
    /// Text rather than an [`EventType`]: during a rolling update a newer node may record
    /// types this version does not know.
    #[serde(rename = "type")]
    pub kind: String,
    pub status: EventStatus,
    pub tries: u32,
    pub last_error: Option<String>,
    pub created_at: Timestamp,
}

/// An event on its way to the webhook endpoint.
#[derive(Clone, Debug)]
pub struct Delivery {
    pub event_id: String,
    pub payload: String,
    pub traceparent: Option<String>,
    /// Tries started so far, including the running one.
    pub tries: u32,
}

/// A sortable unique identifier such as `upl_0198c2…`.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7().simple())
}
