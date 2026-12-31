//! Apple APNs Broadcast Channel management client (Phase 3C).
//!
//! Creates and deletes Live Activity broadcast channels against Apple's channel management host
//! (`api-manage-broadcast.push.apple.com:2196` / sandbox `:2195`, or a configured simulator URL)
//! over HTTP/2 with APNs ES256 token authentication.

use std::time::Duration;

use bytes::Bytes;
use http::{
    HeaderValue, Method, Request,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{access::apns_authorization, authority};
use crate::{
    config::ApnsConfig,
    message::Environment,
    model::now,
    transport::{Connector, SendError},
};

const CHANNEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Why Apple's channel management host refused or failed a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelError {
    CredentialsRefused,
    FeatureNotEnabled,
    LimitReached,
    TopicRefused,
    Unavailable,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AppleError {
    reason: Box<str>,
}

/// Creates a Live Activity broadcast channel at Apple and returns its base64 `apns-channel-id`.
pub async fn create_channel(
    connector: &Connector,
    config: &ApnsConfig,
    environment: Environment,
    stores: u8,
) -> Result<Box<str>, ChannelError> {
    let url = config.channels_url_for(environment);
    let auth = apns_authorization(&config.team_id, config.key_for(environment), now());
    let path = format!("/1/apps/{}/channels", config.topic);
    let payload = json!({
        "message-storage-policy": stores,
        "push-type": "LiveActivity",
    });
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(&path)
        .header(AUTHORIZATION, auth)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(
            "apns-request-id",
            HeaderValue::from_str(&Uuid::now_v7().to_string()).expect("UUID is ASCII"),
        )
        .body(Bytes::from(payload.to_string()))
        .expect("valid channel create request");
    if let Some(v) = request.headers_mut().get_mut(AUTHORIZATION) {
        v.set_sensitive(true);
    }
    let answer = connector
        .send_h2(authority(url), request, CHANNEL_REQUEST_TIMEOUT)
        .await
        .map_err(map_send_error)?;
    if answer.status.as_u16() == 201 {
        let id = answer
            .headers
            .get("apns-channel-id")
            .and_then(|value| value.to_str().ok())
            .filter(|id| !id.is_empty())
            .ok_or(ChannelError::Unavailable)?;
        return Ok(id.into());
    }
    Err(classify_error(answer.status.as_u16(), &answer.body))
}

/// Deletes a Live Activity broadcast channel at Apple. Treating `ChannelNotRegistered` as success
/// allows cleaning up local state if the channel was already removed on Apple's side.
pub async fn delete_channel(
    connector: &Connector,
    config: &ApnsConfig,
    environment: Environment,
    channel_id: &str,
) -> Result<(), ChannelError> {
    let url = config.channels_url_for(environment);
    let auth = apns_authorization(&config.team_id, config.key_for(environment), now());
    let path = format!("/1/apps/{}/channels", config.topic);
    let mut channel_header =
        HeaderValue::from_str(channel_id).map_err(|_| ChannelError::Unavailable)?;
    channel_header.set_sensitive(true);
    let mut request = Request::builder()
        .method(Method::DELETE)
        .uri(&path)
        .header(AUTHORIZATION, auth)
        .header("apns-channel-id", channel_header)
        .header(
            "apns-request-id",
            HeaderValue::from_str(&Uuid::now_v7().to_string()).expect("UUID is ASCII"),
        )
        .body(Bytes::new())
        .expect("valid channel delete request");
    if let Some(v) = request.headers_mut().get_mut(AUTHORIZATION) {
        v.set_sensitive(true);
    }
    let answer = connector
        .send_h2(authority(url), request, CHANNEL_REQUEST_TIMEOUT)
        .await
        .map_err(map_send_error)?;
    let status = answer.status.as_u16();
    if status == 204 {
        return Ok(());
    }
    let error: AppleError = serde_json::from_slice(&answer.body).unwrap_or_default();
    if status == 400 && &*error.reason == "ChannelNotRegistered" {
        return Ok(());
    }
    Err(classify_error(status, &answer.body))
}

fn map_send_error(_error: SendError) -> ChannelError {
    ChannelError::Unavailable
}

fn classify_error(status: u16, body: &[u8]) -> ChannelError {
    let error: AppleError = serde_json::from_slice(body).unwrap_or_default();
    match (status, &*error.reason) {
        (403, "TopicMismatch") | (400, "TopicDisallowed" | "BadTopic") => {
            ChannelError::TopicRefused
        }
        (403, _) => ChannelError::CredentialsRefused,
        (400, "FeatureNotEnabled") => ChannelError::FeatureNotEnabled,
        (400, "CannotCreateChannelConfig") => ChannelError::LimitReached,
        _ => ChannelError::Unavailable,
    }
}
