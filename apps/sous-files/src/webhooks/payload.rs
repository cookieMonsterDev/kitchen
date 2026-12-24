//! Webhook bodies, in the shape Standard Webhooks recommends.

use jiff::Timestamp;
use serde::Serialize;

use crate::model::{
    EventType, File, Job, JobStatus, Metadata, NewEvent, Rejection, Upload, UploadStatus, new_id,
};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    job: Option<&'a Job>,
    #[serde(skip_serializing_if = "Option::is_none")]
    jobs: Option<&'a [Job]>,
}

#[derive(Serialize)]
struct UploadData<'a> {
    id: &'a str,
    status: UploadStatus,
    bucket: &'a str,
    key: &'a str,
    owner: &'a str,
    external_id: Option<&'a str>,
    recipe: Option<&'a str>,
    metadata: &'a Metadata,
    created_at: Timestamp,
}

impl<'a> From<&'a Upload> for Data<'a> {
    fn from(upload: &'a Upload) -> Self {
        Self {
            upload: UploadData {
                id: &upload.id,
                status: upload.status,
                bucket: &upload.bucket,
                key: &upload.key,
                owner: &upload.owner,
                external_id: upload.external_id.as_deref(),
                recipe: upload.recipe.as_deref(),
                metadata: &upload.metadata,
                created_at: upload.created_at,
            },
            file: upload.file.as_ref(),
            rejection: upload.rejection.as_ref(),
            job: None,
            jobs: None,
        }
    }
}

/// Describes `upload` as it is after the change that `kind` reports.
pub fn upload_event(kind: EventType, upload: &Upload) -> NewEvent {
    new_event(kind, upload.into())
}

/// Reports that all jobs have ended, or that there were none.
pub fn file_ready(upload: &Upload, jobs: &[Job]) -> NewEvent {
    let data = Data {
        jobs: Some(jobs),
        ..upload.into()
    };
    new_event(EventType::FileReady, data)
}

/// The events of a job that ended: its own, and `file.ready` when no job is pending.
pub fn job_events(upload: &Upload, jobs: &[Job], ended: &Job) -> Vec<NewEvent> {
    let kind = if ended.status == JobStatus::Completed {
        EventType::JobCompleted
    } else {
        EventType::JobFailed
    };
    let data = Data {
        job: Some(ended),
        ..upload.into()
    };
    let mut events = vec![new_event(kind, data)];
    if jobs.iter().all(|job| job.status != JobStatus::Pending) {
        events.push(file_ready(upload, jobs));
    }
    events
}

fn new_event(kind: EventType, data: Data) -> NewEvent {
    let payload = Payload {
        kind,
        timestamp: Timestamp::now(),
        data,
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
    use crate::{
        model::{Media, Output},
        testing::file,
    };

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
            recipe: Some("photo".to_owned()),
            metadata: Metadata::from_iter([("album".to_owned(), json!({"id": 7}))]),
            multipart: None,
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

    fn job(name: &str, status: JobStatus) -> Job {
        Job {
            id: format!("job_{name}"),
            name: name.to_owned(),
            kind: "convert".to_owned(),
            status,
            attempts: 1,
            outputs: vec![],
            error: None,
            finished_at: None,
        }
    }

    fn body(event: &NewEvent) -> Value {
        let mut body: Value = serde_json::from_str(&event.payload).unwrap();
        assert_eq!(body["type"], event.kind.as_str());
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
            "recipe": "photo",
            "metadata": {"album": {"id": 7}},
            "created_at": "2026-12-23T09:30:00Z",
        })
    }

    #[test]
    fn describes_a_verified_file() {
        let upload = Upload {
            file: Some(File {
                checksum_sha256: Some("q80=".to_owned()),
                ..file()
            }),
            ..upload(UploadStatus::Completed)
        };
        let expected = json!({
            "type": "upload.completed",
            "timestamp": null,
            "data": {
                "upload": upload_data("completed"),
                "file": {
                    "size": 42,
                    "content_type": "image/png",
                    "checksum_sha256": "q80=",
                    "version": {"etag": "\"1\"", "version_id": null},
                    "media": null,
                },
            },
        });
        assert_eq!(
            body(&upload_event(EventType::UploadCompleted, &upload)),
            expected
        );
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
        assert_eq!(
            body(&upload_event(EventType::UploadRejected, &upload)),
            expected
        );
    }

    #[test]
    fn describes_an_ended_job_and_the_ready_file() {
        let upload = Upload {
            file: Some(File {
                media: Some(Media {
                    width: Some(4000),
                    height: Some(3000),
                    ..Media::default()
                }),
                ..file()
            }),
            ..upload(UploadStatus::Completed)
        };
        let ended = Job {
            outputs: vec![Output {
                key: "ann/cat.png.outputs/web/file.avif".to_owned(),
                content_type: "image/avif".to_owned(),
                size: 7,
                width: Some(4000),
                height: Some(3000),
                duration_seconds: None,
            }],
            finished_at: Some(upload.created_at),
            ..job("web", JobStatus::Completed)
        };
        let events = job_events(&upload, std::slice::from_ref(&ended), &ended);

        let job = json!({
            "id": "job_web",
            "name": "web",
            "kind": "convert",
            "status": "completed",
            "attempts": 1,
            "outputs": [{
                "key": "ann/cat.png.outputs/web/file.avif",
                "content_type": "image/avif",
                "size": 7,
                "width": 4000,
                "height": 3000,
                "duration_seconds": null,
            }],
            "error": null,
            "finished_at": "2026-12-23T09:30:00Z",
        });
        let file = json!({
            "size": 42,
            "content_type": "image/png",
            "checksum_sha256": null,
            "version": {"etag": "\"1\"", "version_id": null},
            "media": {
                "width": 4000,
                "height": 3000,
                "duration_seconds": null,
                "video_codec": null,
                "audio_codec": null,
            },
        });
        let upload = upload_data("completed");
        let expected = [
            json!({
                "type": "job.completed",
                "timestamp": null,
                "data": {"upload": upload, "file": file, "job": job},
            }),
            json!({
                "type": "file.ready",
                "timestamp": null,
                "data": {"upload": upload, "file": file, "jobs": [job]},
            }),
        ];
        assert_eq!(events.iter().map(body).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn reports_the_ready_file_after_the_last_job() {
        let upload = upload(UploadStatus::Completed);
        let ended = job("web", JobStatus::Failed);
        for (other, expected) in [
            (JobStatus::Pending, &[EventType::JobFailed][..]),
            (
                JobStatus::Completed,
                &[EventType::JobFailed, EventType::FileReady],
            ),
            (
                JobStatus::Failed,
                &[EventType::JobFailed, EventType::FileReady],
            ),
        ] {
            let jobs = [job("thumbnail", other), ended.clone()];
            let kinds: Vec<_> = job_events(&upload, &jobs, &ended)
                .iter()
                .map(|event| event.kind)
                .collect();
            assert_eq!(kinds, expected, "{other:?}");
        }
    }
}
