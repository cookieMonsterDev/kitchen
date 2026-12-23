//! Webhook bodies, in the shape Standard Webhooks recommends.

use jiff::Timestamp;
use serde::Serialize;

use crate::model::{EventType, File, Metadata, NewEvent, Rejection, Upload, UploadStatus, new_id};

#[derive(Serialize)]
struct Payload<'a> {
    #[serde(rename = "type")]
    kind: EventType,
    timestamp: Timestamp,
    data: Data<'a>,
}

#[derive(Serialize)]
struct Data<'a> {
    upload: UploadData<'a>,
    file: Option<&'a File>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rejection: Option<&'a Rejection>,
}

#[derive(Serialize)]
struct UploadData<'a> {
    id: &'a str,
    status: UploadStatus,
    bucket: &'a str,
    key: &'a str,
    owner: &'a str,
    external_id: Option<&'a str>,
    metadata: &'a Metadata,
    created_at: Timestamp,
}

/// Describes `upload` as it is after the change that `kind` reports.
pub fn upload_event(kind: EventType, upload: &Upload) -> NewEvent {
    let payload = Payload {
        kind,
        timestamp: Timestamp::now(),
        data: Data {
            upload: UploadData {
                id: &upload.id,
                status: upload.status,
                bucket: &upload.bucket,
                key: &upload.key,
                owner: &upload.owner,
                external_id: upload.external_id.as_deref(),
                metadata: &upload.metadata,
                created_at: upload.created_at,
            },
            file: upload.file.as_ref(),
            rejection: upload.rejection.as_ref(),
        },
    };
    NewEvent {
        id: new_id("evt"),
        kind,
        payload: serde_json::to_string(&payload).expect("payloads serialize to JSON"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::model::FileVersion;

    fn upload(status: UploadStatus) -> Upload {
        let created_at = "2026-12-23T09:30:00Z".parse().unwrap();
        Upload {
            id: "upl_1".to_owned(),
            bucket: "photos".to_owned(),
            key: "ann/cat.png".to_owned(),
            content_type: "image/png".to_owned(),
            size: 42,
            checksum_sha256: None,
            owner: "ann".to_owned(),
            external_id: Some("7".to_owned()),
            metadata: Metadata::from_iter([("album".to_owned(), json!({"id": 7}))]),
            traceparent: None,
            status,
            created_at,
            expires_at: created_at,
            checks_end_at: created_at,
            tries: 1,
            file: None,
            rejection: None,
            finished_at: None,
        }
    }

    fn body(kind: EventType, upload: &Upload) -> Value {
        let mut body: Value = serde_json::from_str(&upload_event(kind, upload).payload).unwrap();
        let timestamp = body["timestamp"].take();
        timestamp.as_str().unwrap().parse::<Timestamp>().unwrap();
        body
    }

    fn upload_data(status: &str) -> Value {
        json!({
            "id": "upl_1",
            "status": status,
            "bucket": "photos",
            "key": "ann/cat.png",
            "owner": "ann",
            "external_id": "7",
            "metadata": {"album": {"id": 7}},
            "created_at": "2026-12-23T09:30:00Z",
        })
    }

    #[test]
    fn describes_a_verified_file() {
        let upload = Upload {
            file: Some(File {
                size: 42,
                content_type: "image/png".to_owned(),
                checksum_sha256: Some("q80=".to_owned()),
                version: FileVersion {
                    etag: "\"1\"".to_owned(),
                    version_id: None,
                },
            }),
            ..upload(UploadStatus::Completed)
        };
        let expected = json!({
            "type": "file.ready",
            "timestamp": null,
            "data": {
                "upload": upload_data("completed"),
                "file": {
                    "size": 42,
                    "content_type": "image/png",
                    "checksum_sha256": "q80=",
                    "version": {"etag": "\"1\"", "version_id": null},
                },
            },
        });
        assert_eq!(body(EventType::FileReady, &upload), expected);
    }

    #[test]
    fn describes_a_rejection() {
        let upload = Upload {
            rejection: Some(Rejection {
                code: "size_mismatch".to_owned(),
                message: "too small".to_owned(),
            }),
            ..upload(UploadStatus::Rejected)
        };
        let expected = json!({
            "type": "upload.rejected",
            "timestamp": null,
            "data": {
                "upload": upload_data("rejected"),
                "file": null,
                "rejection": {"code": "size_mismatch", "message": "too small"},
            },
        });
        assert_eq!(body(EventType::UploadRejected, &upload), expected);
    }
}
