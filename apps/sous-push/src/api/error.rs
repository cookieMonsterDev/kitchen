use std::{borrow::Cow, num::NonZeroU32, time::Duration};

use axum::{
    Json,
    extract::rejection::QueryRejection,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use kitchen_config::safe_hint;
use serde_json::json;

use crate::{model::AppName, providers::TooLarge, reason::Reason, store::StoreError};

const UNAVAILABLE_RETRY_AFTER: Duration = Duration::from_secs(1);

pub type Message = Cow<'static, str>;

/// Every answer that is not a success. The API reference in sous-docs lists the codes.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: Message,
    retry_after: Option<Duration>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<Message>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn unauthorized(message: &'static str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    /// The API key or the token does not have this permission.
    pub fn forbidden(permission: &str) -> Self {
        let message = format!("this needs the permission {permission}");
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    /// The token of an app names another device.
    pub fn other_device() -> Self {
        let message = "this token is for one device, which is another one";
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    /// Does not tell whether the app exists, or only the API key may not use it.
    pub fn unknown_app() -> Self {
        let message = "this API key has no such app";
        Self::new(StatusCode::NOT_FOUND, "unknown_app", message)
    }

    pub fn not_found(message: &'static str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn method_not_allowed() -> Self {
        let message = "this path does not support the method";
        let status = StatusCode::METHOD_NOT_ALLOWED;
        Self::new(status, "method_not_allowed", message)
    }

    pub fn malformed_json(message: impl Into<Message>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "malformed_json", message)
    }

    pub fn unsupported_media_type() -> Self {
        let message = "send JSON with Content-Type: application/json";
        let status = StatusCode::UNSUPPORTED_MEDIA_TYPE;
        Self::new(status, "unsupported_media_type", message)
    }

    pub fn invalid_cursor() -> Self {
        let message = "cursor must be the next_cursor of an earlier page of this list";
        Self::new(StatusCode::BAD_REQUEST, "invalid_cursor", message)
    }

    pub fn body_too_large(max_bytes: usize) -> Self {
        let message = format!("this request can have at most {max_bytes} bytes");
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large", message)
    }

    /// `setting` is the part of the configuration that turns it on, such as `fcm`.
    pub fn feature_off(feature: &str, app: &AppName, setting: &str) -> Self {
        let message = format!("{feature} is off for this app; set `apps.{app}.{setting}`");
        Self::new(StatusCode::CONFLICT, "feature_off", message)
    }

    /// A provider does not let the server do what the request needs.
    pub fn credentials_refused(message: &'static str) -> Self {
        Self::new(StatusCode::CONFLICT, "credentials_refused", message)
    }

    pub fn idempotency_conflict() -> Self {
        let message = "this Idempotency-Key was used for another request";
        Self::new(StatusCode::CONFLICT, "idempotency_conflict", message)
    }

    pub fn already_sending() -> Self {
        let message = "nothing could be cancelled, because it is being sent";
        Self::new(StatusCode::CONFLICT, "already_sending", message)
    }

    pub fn already_finished() -> Self {
        let message = "it has already ended";
        Self::new(StatusCode::CONFLICT, "already_finished", message)
    }

    pub fn channel_exists() -> Self {
        let message = "an activity channel with this name already exists in this environment";
        Self::new(StatusCode::CONFLICT, "channel_exists", message)
    }

    pub fn missing_variable(message: impl Into<Message>) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        Self::new(status, "missing_variable", message)
    }

    /// The message names the field that is wrong, but does not quote it.
    pub fn invalid_request(message: impl Into<Message>) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        Self::new(status, "invalid_request", message)
    }

    /// A row of an import that has nothing wrong in itself.
    pub fn invalid_row(reason: Reason, message: &'static str) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, reason.code(), message)
    }

    pub fn must_be_one_of(field: &str, names: impl Iterator<Item = &'static str>) -> Self {
        let names: Vec<_> = names.map(|name| format!("`{name}`")).collect();
        Self::invalid_request(format!("{field} must be one of {}", names.join(", ")))
    }

    pub fn unknown_category(message: impl Into<Message>) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        Self::new(status, "unknown_category", message)
    }

    pub fn too_many_recipients(message: impl Into<Message>) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        Self::new(status, "too_many_recipients", message)
    }

    /// The limit never allows this request, so the answer does not say when to come back.
    pub fn too_many_for_a_user(limit: NonZeroU32) -> Self {
        Self::invalid_request(format!(
            "the request has more messages for one user than `messages_per_user_per_minute` of this \
             API key, which is {limit}"
        ))
    }

    pub fn payload_too_large(too_large: TooLarge) -> Self {
        let TooLarge {
            provider,
            size,
            limit,
        } = too_large;
        let provider = provider.name();
        let message = format!("the message has {size} bytes for {provider}, which allows {limit}");
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        Self::new(status, "payload_too_large", message)
    }

    /// Names the message of a batch that has the error.
    pub fn in_message(self, index: usize) -> Self {
        Self {
            message: format!("messages[{index}]: {}", self.message).into(),
            ..self
        }
    }

    pub fn rate_limited(message: &'static str, retry_after: Duration) -> Self {
        Self {
            retry_after: Some(retry_after),
            ..Self::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message)
        }
    }

    /// Says how many users are over the limit, but not who.
    pub fn user_rate_limited(users: usize, retry_after: Duration) -> Self {
        let message = format!("too many messages for {users} of the users in this request");
        Self {
            retry_after: Some(retry_after),
            ..Self::new(StatusCode::TOO_MANY_REQUESTS, "user_rate_limited", message)
        }
    }

    /// The bodies of other requests need all of it.
    pub fn out_of_memory() -> Self {
        Self::unavailable("the node has no memory left for the request")
    }

    pub fn unavailable(message: &'static str) -> Self {
        Self {
            retry_after: Some(UNAVAILABLE_RETRY_AFTER),
            ..Self::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
        }
    }

    /// What the request did before stays, so a repeat goes on from there.
    pub fn firebase_unavailable(wait: Option<Duration>) -> Self {
        let message = "Firebase does not answer now; repeat the request, which goes on with the rows \
                       that are not imported";
        Self {
            retry_after: Some(wait.unwrap_or(UNAVAILABLE_RETRY_AFTER)),
            ..Self::unavailable(message)
        }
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

impl ApiError {
    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn into_message(self) -> Message {
        self.message
    }
}

#[cfg(test)]
impl ApiError {
    pub fn status(&self) -> u16 {
        self.status.as_u16()
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Clients do not get the reason, which the [`Node`](super::Node) logs.
impl From<StoreError> for ApiError {
    fn from(_: StoreError) -> Self {
        Self::unavailable("the database is unavailable or overloaded")
    }
}

/// The handlers read all values as text, so only names can be wrong here.
impl From<QueryRejection> for ApiError {
    fn from(rejection: QueryRejection) -> Self {
        let hint = safe_hint(&rejection.body_text(), "parameters");
        Self::invalid_request(match hint {
            Some(hint) => format!("the query has an unknown parameter, {hint}"),
            None => "the query has a parameter twice".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use serde_json::Value;

    use super::*;
    use crate::model::ProviderKind;

    async fn read(error: ApiError) -> (StatusCode, Option<String>, Value) {
        let response = error.into_response();
        let status = response.status();
        let retry_after = response.headers().get(header::RETRY_AFTER);
        let retry_after = retry_after.map(|value| value.to_str().unwrap().to_owned());
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, retry_after, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn names_the_setting_that_turns_a_feature_on() {
        let error = ApiError::feature_off("fcm", &"shop".into(), "fcm");
        let (status, retry_after, body) = read(error).await;
        assert_eq!((status, retry_after), (StatusCode::CONFLICT, None));
        let message = "fcm is off for this app; set `apps.shop.fcm`";
        let expected = json!({ "error": { "code": "feature_off", "message": message } });
        assert_eq!(body, expected);
    }

    #[tokio::test]
    async fn a_client_that_waits_as_told_is_not_too_early() {
        let error = ApiError::rate_limited("too many requests", Duration::from_millis(1001));
        let (_, retry_after, _) = read(error).await;
        assert_eq!(retry_after.as_deref(), Some("2"));
        let (status, retry_after, _) = read(StoreError::Busy.into()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(retry_after.as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn tells_how_much_is_too_large() {
        let too_large = TooLarge {
            provider: ProviderKind::Fcm,
            size: 5000,
            limit: 4096,
        };
        let error = ApiError::payload_too_large(too_large).in_message(7);
        let (_, _, body) = read(error).await;
        assert_eq!(
            body["error"]["message"],
            "messages[7]: the message has 5000 bytes for fcm, which allows 4096"
        );
    }
}
