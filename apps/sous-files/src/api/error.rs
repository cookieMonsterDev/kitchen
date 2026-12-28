use std::{borrow::Cow, time::Duration};

use axum::{
    Json,
    extract::rejection::{JsonRejection, QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;
use tracing::warn;

use crate::{model::Rejection, storage::StorageError, store::StoreError};

const UNAVAILABLE_RETRY_AFTER: Duration = Duration::from_secs(1);

/// Every answer that is not a success. The API reference in sous-docs lists the codes.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: Cow<'static, str>,
    message: Cow<'static, str>,
    retry_after: Option<Duration>,
}

impl ApiError {
    fn new(
        status: StatusCode,
        code: impl Into<Cow<'static, str>>,
        message: impl Into<Cow<'static, str>>,
        retry_after: Option<Duration>,
    ) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            retry_after,
        }
    }

    pub fn unauthorized(message: &'static str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message, None)
    }

    pub fn unknown_event() -> Self {
        let message = "the body is not an event of a supported sender";
        Self::new(StatusCode::BAD_REQUEST, "unknown_event", message, None)
    }

    pub fn invalid_cursor() -> Self {
        let message = "cursor must be the next_cursor of an earlier page of this list";
        Self::new(StatusCode::BAD_REQUEST, "invalid_cursor", message, None)
    }

    pub fn body_too_large(message: &'static str) -> Self {
        let status = StatusCode::PAYLOAD_TOO_LARGE;
        Self::new(status, "body_too_large", message, None)
    }

    /// Does not tell whether the bucket exists.
    pub fn forbidden() -> Self {
        let message = "this API key may not use this bucket and key";
        Self::new(StatusCode::FORBIDDEN, "forbidden", message, None)
    }

    pub fn not_found(message: &'static str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message, None)
    }

    pub fn method_not_allowed() -> Self {
        let message = "this path does not support the method";
        let status = StatusCode::METHOD_NOT_ALLOWED;
        Self::new(status, "method_not_allowed", message, None)
    }

    pub fn conflict(code: &'static str, message: &'static str) -> Self {
        Self::new(StatusCode::CONFLICT, code, message, None)
    }

    pub fn upload_deleted() -> Self {
        Self::conflict("upload_deleted", "the files of this upload were deleted")
    }

    pub fn invalid_request(message: impl Into<Cow<'static, str>>) -> Self {
        Self::unprocessable("invalid_request", message)
    }

    pub fn unprocessable(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message, None)
    }

    pub fn too_many(code: &'static str, message: &'static str, retry_after: Duration) -> Self {
        let status = StatusCode::TOO_MANY_REQUESTS;
        Self::new(status, code, message, Some(retry_after))
    }

    pub fn unavailable(message: &'static str) -> Self {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        Self::new(
            status,
            "unavailable",
            message,
            Some(UNAVAILABLE_RETRY_AFTER),
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": { "code": self.code, "message": self.message } });
        let mut response = (self.status, Json(body)).into_response();
        let headers = response.headers_mut();
        if self.status == StatusCode::UNAUTHORIZED {
            let scheme = HeaderValue::from_static("Bearer");
            headers.insert(header::WWW_AUTHENTICATE, scheme);
        }
        if let Some(retry_after) = self.retry_after {
            // Rounded up, so that a client that waits exactly this long is not too early.
            let seconds = retry_after.as_millis().div_ceil(1000).max(1) as u64;
            headers.insert(header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

/// Logs the reason, which clients do not get.
impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        warn!(%error, "a request failed");
        Self::unavailable("the database is unavailable or overloaded")
    }
}

/// Logs the reason, which clients do not get.
impl From<StorageError> for ApiError {
    fn from(error: StorageError) -> Self {
        warn!(%error, "a request failed");
        Self::unavailable("the bucket is unavailable")
    }
}

/// For a file that was checked during the request.
impl From<Rejection> for ApiError {
    fn from(Rejection { code, message }: Rejection) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message, None)
    }
}

impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        let status = rejection.status();
        let code = match status {
            StatusCode::UNPROCESSABLE_ENTITY => "invalid_request",
            StatusCode::PAYLOAD_TOO_LARGE => "body_too_large",
            StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
            _ => "malformed_json",
        };
        Self::new(status, code, rejection.body_text(), None)
    }
}

impl From<QueryRejection> for ApiError {
    fn from(rejection: QueryRejection) -> Self {
        Self::invalid_request(rejection.body_text())
    }
}
