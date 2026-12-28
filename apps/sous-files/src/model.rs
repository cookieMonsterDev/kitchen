//! The records that the modules share. `GLOSSARY.md` defines the terms.

use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::recipes::JobSpec;

/// An enum stored and sent as text.
macro_rules! text_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }

        impl $name {
            /// The texts of all variants.
            pub const TEXTS: &[&str] = &[$($text),+];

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

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                let unknown = |_| serde::de::Error::unknown_variant(&text, Self::TEXTS);
                text.parse().map_err(unknown)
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
    UploadDeleted => "upload.deleted",
    JobCompleted => "job.completed",
    JobFailed => "job.failed",
    FileReady => "file.ready",
});

text_enum!(EventStatus {
    Pending => "pending",
    Delivered => "delivered",
    Failed => "failed",
});

text_enum!(JobStatus {
    Pending => "pending",
    Completed => "completed",
    Failed => "failed",
});

// The concurrency limit a job counts against.
text_enum!(JobClass {
    Image => "image",
    Video => "video",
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
    /// `None` means no processing.
    pub recipe: Option<String>,
    pub metadata: Metadata,
    pub multipart: Option<Multipart>,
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
    pub recipe: Option<String>,
    pub metadata: Metadata,
    pub multipart: Option<Multipart>,
    pub traceparent: Option<String>,
    pub status: UploadStatus,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub checks_end_at: Timestamp,
    /// Checks started since the last one that did not fail.
    pub tries: u32,
    pub file: Option<File>,
    pub rejection: Option<Rejection>,
    pub finished_at: Option<Timestamp>,
    /// When the API was asked to cancel the upload or to delete its file.
    pub deleted_at: Option<Timestamp>,
}

impl Upload {
    /// How the keys of all files start that jobs store.
    pub fn outputs_prefix(&self) -> String {
        outputs_prefix(&self.key)
    }

    /// Whether it was deleted while it waited for its file.
    pub fn is_cancelled(&self) -> bool {
        self.rejection == Some(Rejection::cancelled())
    }
}

impl From<NewUpload> for Upload {
    fn from(new: NewUpload) -> Self {
        Self {
            id: new.id,
            bucket: new.bucket,
            key: new.key,
            content_type: new.content_type,
            size: new.size,
            checksum_sha256: new.checksum_sha256,
            owner: new.owner,
            external_id: new.external_id,
            recipe: new.recipe,
            metadata: new.metadata,
            multipart: new.multipart,
            traceparent: new.traceparent,
            status: UploadStatus::Pending,
            created_at: new.created_at,
            expires_at: new.expires_at,
            checks_end_at: new.checks_end_at,
            tries: 0,
            file: None,
            rejection: None,
            finished_at: None,
            deleted_at: None,
        }
    }
}

/// How the keys of all files start that jobs store for the file at `key`.
pub fn outputs_prefix(key: &str) -> String {
    format!("{key}.outputs/")
}

/// How the file of an upload is sent in parts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Multipart {
    /// The provider's ID.
    pub id: String,
    /// Of every part but the last, which has the rest.
    pub part_size: u64,
}

/// A verified file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub size: u64,
    pub content_type: String,
    pub checksum_sha256: Option<String>,
    pub version: FileVersion,
    /// `None` until a job has examined the file.
    pub media: Option<Media>,
}

/// What a file shows or plays. Sizes are as displayed, after rotation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// `None` for a still image, like the codecs.
    pub duration_seconds: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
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

impl Rejection {
    /// Of an upload that was deleted while it waited for its file.
    pub fn cancelled() -> Self {
        Self {
            code: "cancelled".to_owned(),
            message: "the upload was deleted before it completed".to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct NewJob {
    pub id: String,
    pub name: String,
    pub class: JobClass,
    pub spec: JobSpec,
}

/// How often a job is tried before it fails.
pub const MAX_ATTEMPTS: u32 = 3;

/// A job as the API and the webhooks show it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    /// Text, because a newer node may record kinds this version does not know.
    pub kind: String,
    pub status: JobStatus,
    pub attempts: u32,
    pub outputs: Vec<Output>,
    pub error: Option<JobError>,
    pub finished_at: Option<Timestamp>,
}

/// A file that a job stored in the bucket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub key: String,
    pub content_type: String,
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_seconds: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobError {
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

/// A job or an event in a list, where it is not part of its upload.
#[derive(Clone, Debug, Serialize)]
pub struct Listed<T> {
    #[serde(flatten)]
    pub item: T,
    pub upload_id: String,
}

/// Whose events a webhook gets.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DeliveryScope {
    /// Also those of API keys that are not configured any more.
    All,
    /// Those of these API keys, of which there is at least one.
    ApiKeys(BTreeSet<String>),
}

impl DeliveryScope {
    /// The API keys if it is limited to some.
    pub fn api_keys(&self) -> impl Iterator<Item = &String> {
        match self {
            Self::All => None,
            Self::ApiKeys(ids) => Some(ids),
        }
        .into_iter()
        .flatten()
    }

    pub fn includes(&self, api_key_id: &str) -> bool {
        match self {
            Self::All => true,
            Self::ApiKeys(ids) => ids.contains(api_key_id),
        }
    }
}

/// An event on its way to a webhook.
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

/// An ID that sorts before all those that [`new_id`] makes from this time on.
pub fn first_id_at(prefix: &str, time: Timestamp) -> String {
    let milliseconds = time.as_millisecond().max(0);
    format!("{prefix}_{milliseconds:012x}{:020x}", 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_id_of_a_time_separates_older_from_newer_ones() {
        let before = Timestamp::now();
        let id = new_id("upl");
        let after = Timestamp::now() + std::time::Duration::from_millis(1);
        let (first, next) = (first_id_at("upl", before), first_id_at("upl", after));
        assert!(first < id && id < next, "{first} {id} {next}");
        assert_eq!(first.len(), id.len());
    }
}
