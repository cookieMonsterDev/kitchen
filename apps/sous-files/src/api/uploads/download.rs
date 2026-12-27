//! Presigned URLs to download the file of an upload or one of its outputs.

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    body::HttpBody,
    extract::{FromRequest, Request, State, rejection::JsonRejection},
};
use jiff::Timestamp;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use super::{current_second, no_such_upload, permitted_bucket, request::is_content_type};
use crate::{
    api::{Api, error::ApiError, id::Id},
    config::ApiKey,
    model::{Job, JobStatus, UploadStatus},
    storage::ResponseOverrides,
    store::UploadDetails,
};

const DEFAULT_LIFETIME: Duration = Duration::from_mins(5);

/// The longest name that common file systems accept.
const MAX_FILENAME_BYTES: usize = 255;
const MAX_CACHE_CONTROL_BYTES: usize = 255;

/// Encodes a little more than RFC 8187 asks for, which is always valid.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_');

/// The body of a request for a download URL. All of it is optional.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadRequest {
    /// Without it, the URL is for the file of the upload.
    output_key: Option<String>,
    lifetime_seconds: Option<u32>,
    filename: Option<String>,
    disposition: Option<Disposition>,
    content_type: Option<String>,
    cache_control: Option<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Disposition {
    Inline,
    Attachment,
}

/// Has no `Debug`, so that the URL cannot reach a log by accident.
#[derive(Serialize)]
pub struct DownloadBody {
    url: String,
    expires_at: Timestamp,
}

pub async fn download(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    Id(id): Id,
    request: Request,
) -> Result<Json<DownloadBody>, ApiError> {
    let request = read_body(request).await?;
    let lifetime = request.lifetime(api.uploads.max_download_url_lifetime)?;
    request.validate()?;
    let UploadDetails { upload, jobs, .. } = api
        .store
        .upload(&api_key.id, &id)
        .await?
        .ok_or_else(no_such_upload)?;
    // The configuration of the API key can have changed since it created the upload.
    let bucket = permitted_bucket(&api, &api_key, &upload.bucket, &upload.key)?;
    if upload.status != UploadStatus::Completed {
        return Err(ApiError::conflict(
            "upload_not_completed",
            "only the files of a completed upload can be downloaded",
        ));
    }
    if upload.deleted_at.is_some() {
        return Err(ApiError::upload_deleted());
    }
    let (key, version) = match &request.output_key {
        Some(output_key) if !has_output(&jobs, output_key) => {
            return Err(ApiError::unprocessable(
                "unknown_output",
                "no completed job of this upload has an output with this key",
            ));
        }
        Some(output_key) => (output_key, None),
        None => (&upload.key, upload.file.as_ref().map(|file| &file.version)),
    };

    let signed_at = current_second();
    let content_disposition = request.content_disposition();
    let overrides = ResponseOverrides {
        cache_control: request.cache_control.as_deref(),
        content_disposition: content_disposition.as_deref(),
        content_type: request.content_type.as_deref(),
    };
    Ok(Json(DownloadBody {
        url: bucket.presign_get(key, version, overrides, signed_at, lifetime),
        expires_at: signed_at + lifetime,
    }))
}

/// A request without a body asks for the defaults, and then needs no `Content-Type` either.
async fn read_body(request: Request) -> Result<DownloadRequest, JsonRejection> {
    if request.body().is_end_stream() {
        return Ok(DownloadRequest::default());
    }
    let Json(request) = Json::from_request(request, &()).await?;
    Ok(request)
}

/// Compares whole keys with the recorded ones. The start of a key proves nothing: failed jobs
/// leave files behind, and in a URL `<key>.outputs/../<other>` is the file of somebody else.
fn has_output(jobs: &[Job], key: &str) -> bool {
    jobs.iter()
        .filter(|job| job.status == JobStatus::Completed)
        .flat_map(|job| &job.outputs)
        .any(|output| output.key == key)
}

impl DownloadRequest {
    fn lifetime(&self, max: Duration) -> Result<Duration, ApiError> {
        let Some(seconds) = self.lifetime_seconds else {
            return Ok(DEFAULT_LIFETIME.min(max));
        };
        let lifetime = Duration::from_secs(seconds.into());
        if lifetime.is_zero() || lifetime > max {
            return Err(ApiError::invalid_request(format!(
                "lifetime_seconds must be between 1 and {}",
                max.as_secs()
            )));
        }
        Ok(lifetime)
    }

    fn validate(&self) -> Result<(), ApiError> {
        if !self.filename.as_deref().is_none_or(is_filename) {
            return Err(ApiError::invalid_request(
                "filename must have 1 to 255 bytes, no control characters, and no / or \\",
            ));
        }
        if !self.content_type.as_deref().is_none_or(is_content_type) {
            return Err(ApiError::invalid_request(
                "content_type must look like image/png",
            ));
        }
        if !self.cache_control.as_deref().is_none_or(is_cache_control) {
            return Err(ApiError::invalid_request(
                "cache_control must have 1 to 255 visible ASCII characters, with spaces only \
                 between them",
            ));
        }
        Ok(())
    }

    /// The header of RFC 6266. A name that its simple form cannot carry is also there in the
    /// extended form, which every current browser prefers.
    fn content_disposition(&self) -> Option<String> {
        let Some(filename) = &self.filename else {
            return self.disposition.map(|kind| kind.as_str().to_owned());
        };
        let kind = self.disposition.unwrap_or(Disposition::Attachment).as_str();
        let simple = filename.replace(|character| !is_simple(character), "_");
        let mut header = format!("{kind}; filename=\"{simple}\"");
        if simple != *filename {
            let encoded = utf8_percent_encode(filename, ENCODED);
            header.push_str(&format!("; filename*=UTF-8''{encoded}"));
        }
        Some(header)
    }
}

impl Disposition {
    fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Attachment => "attachment",
        }
    }
}

fn is_filename(name: &str) -> bool {
    (1..=MAX_FILENAME_BYTES).contains(&name.len())
        && !name.contains(|character: char| character.is_control() || "/\\".contains(character))
}

/// Whether every browser reads the character in a quoted `filename` as itself. Some decode a `%`.
fn is_simple(character: char) -> bool {
    matches!(character, ' '..='~') && !matches!(character, '"' | '\\' | '%')
}

fn is_cache_control(text: &str) -> bool {
    (1..=MAX_CACHE_CONTROL_BYTES).contains(&text.len())
        && text.trim() == text
        && text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request, response::IntoResponse};
    use serde_json::{Value, json};

    use super::*;
    use crate::model::Output;

    fn request(body: Value) -> DownloadRequest {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn writes_the_name_in_a_form_that_every_browser_reads() {
        for (body, expected) in [
            (json!({}), None),
            (json!({ "disposition": "inline" }), Some("inline")),
            (json!({ "disposition": "attachment" }), Some("attachment")),
            (
                json!({ "filename": "IMG (1); a, 'b'.jpg" }),
                Some("attachment; filename=\"IMG (1); a, 'b'.jpg\""),
            ),
            (
                json!({ "filename": "a.pdf", "disposition": "inline" }),
                Some("inline; filename=\"a.pdf\""),
            ),
            (
                json!({ "filename": "Größe 猫(1)*'.txt" }),
                Some(
                    "attachment; filename=\"Gr__e _(1)*'.txt\"; \
                     filename*=UTF-8''Gr%C3%B6%C3%9Fe%20%E7%8C%AB%281%29%2A%27.txt",
                ),
            ),
            // None of these can end the quoted text or add a parameter.
            (
                json!({ "filename": "a\"; filename=b.exe" }),
                Some(
                    "attachment; filename=\"a_; filename=b.exe\"; \
                     filename*=UTF-8''a%22%3B%20filename%3Db.exe",
                ),
            ),
            (
                json!({ "filename": "100%25.txt" }),
                Some("attachment; filename=\"100_25.txt\"; filename*=UTF-8''100%2525.txt"),
            ),
        ] {
            let header = request(body.clone()).content_disposition();
            assert_eq!(header.as_deref(), expected, "{body}");
        }
    }

    #[test]
    fn accepts_valid_fields() {
        for (field, value) in [
            ("filename", json!("a")),
            ("filename", json!("n".repeat(255))),
            ("filename", json!("..\"%\u{1F373}")),
            ("filename", json!(null)),
            ("content_type", json!("text/plain; charset=utf-8")),
            ("cache_control", json!("private, max-age=60")),
            ("cache_control", json!("c".repeat(255))),
        ] {
            let result = request(json!({ field: value })).validate();
            assert!(result.is_ok(), "{field} {value}: {result:?}");
        }
    }

    #[test]
    fn names_the_invalid_field() {
        for (field, value) in [
            ("filename", json!("")),
            ("filename", json!("n".repeat(256))),
            ("filename", json!("é".repeat(128))),
            ("filename", json!("a\r\nset-cookie: b=c")),
            ("filename", json!("a\0")),
            ("filename", json!("a\u{7f}")),
            ("filename", json!("a\u{85}b")),
            ("filename", json!("../a")),
            ("filename", json!("a\\b")),
            ("content_type", json!("")),
            ("content_type", json!("png")),
            ("content_type", json!(" image/png")),
            ("content_type", json!("image/png\r\nx: y")),
            ("content_type", json!("image/png, text/html")),
            ("cache_control", json!("")),
            ("cache_control", json!(" no-store")),
            ("cache_control", json!("no-store\n")),
            ("cache_control", json!("no-store\r\nx: y")),
            ("cache_control", json!("é")),
            ("cache_control", json!("c".repeat(256))),
        ] {
            let error = request(json!({ field: value })).validate().unwrap_err();
            let message = format!("{error:?}");
            assert!(message.contains(&format!("\"{field} must")), "{message}");
            assert_eq!(error.into_response().status(), 422, "{field} {value}");
        }
    }

    #[test]
    fn limits_the_lifetime() {
        let lifetime = |seconds: Value, max| {
            let request = request(json!({ "lifetime_seconds": seconds }));
            let lifetime = request.lifetime(Duration::from_secs(max)).ok();
            lifetime.map(|lifetime| lifetime.as_secs())
        };
        assert_eq!(lifetime(json!(null), 3600), Some(300));
        assert_eq!(lifetime(json!(null), 60), Some(60));
        assert_eq!(lifetime(json!(1), 60), Some(1));
        assert_eq!(lifetime(json!(60), 60), Some(60));
        assert_eq!(lifetime(json!(61), 60), None);
        assert_eq!(lifetime(json!(0), 60), None);
    }

    #[test]
    fn finds_only_outputs_of_completed_jobs() {
        let job = |status| Job {
            id: "job_1".to_owned(),
            name: "web".to_owned(),
            kind: "convert".to_owned(),
            status,
            attempts: 1,
            outputs: vec![Output {
                key: "a.png.outputs/web/file.webp".to_owned(),
                content_type: "image/webp".to_owned(),
                size: 7,
                width: None,
                height: None,
                duration_seconds: None,
            }],
            error: None,
            finished_at: None,
        };
        for (status, expected) in [
            (JobStatus::Pending, false),
            (JobStatus::Failed, false),
            (JobStatus::Completed, true),
        ] {
            let found = has_output(&[job(status)], "a.png.outputs/web/file.webp");
            assert_eq!(found, expected, "{status:?}");
        }
    }

    #[tokio::test]
    async fn needs_a_content_type_only_for_a_body() {
        let read = async |body: &'static str| read_body(Request::new(Body::from(body))).await;
        assert!(read("").await.is_ok());
        let refused = read("{}").await.err().unwrap();
        assert_eq!(refused.status(), 415);
    }
}
