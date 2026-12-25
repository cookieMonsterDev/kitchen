//! Tells the backend of the app what has happened, in signed requests as Standard Webhooks describes
//! them.

mod signature;

use std::time::Duration;

use anyhow::Context;
use aws_lc_rs::hmac;
use axum::http::{
    HeaderMap, HeaderValue, StatusCode,
    header::{CONTENT_TYPE, RETRY_AFTER},
};
use jiff::{Timestamp, fmt::rfc2822::DateTimeParser};
use reqwest::{Client, Response, Url};
use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use crate::{
    access::unix_seconds,
    config::WebhookSettings,
    node::{Counter, Event, Subject},
    outgoing::{self, RequestError, Throttle},
    telemetry::{Telemetry, current_traceparent},
};

/// Time for the answer.
const TIMEOUT: Duration = Duration::from_secs(15);

const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Where the backend learns what has happened.
pub struct Webhooks {
    url: Url,
    keys: Vec<hmac::Key>,
    client: Client,
    log: Throttle,
    telemetry: Telemetry,
    /// Events that the backend has taken.
    pub delivered: Counter,
    /// Events that it has not taken. Each time counts.
    pub failed: Counter,
}

/// Nobody knows whether the backend has the events.
#[derive(Debug)]
pub struct Failure {
    cause: Cause,
    /// How long the backend asks to wait.
    pub retry_after: Option<Duration>,
}

/// It is logged, so it contains no URL.
#[derive(Debug, thiserror::Error)]
enum Cause {
    #[error("unexpected status {0}")]
    Status(StatusCode),
    #[error(transparent)]
    Request(#[from] RequestError),
}

/// Several events in the form of one.
fn batch(events: &[Event], timestamp: Timestamp) -> Value {
    let events: Vec<_> = events.iter().map(message).collect();
    json!({ "type": "batch", "timestamp": timestamp, "data": { "events": events } })
}

fn message(event: &Event) -> Value {
    let (r#type, data) = match (&event.subject, event.is_there) {
        (Subject::Channel(name), true) => ("channel.occupied", json!({ "channel": name })),
        (Subject::Channel(name), false) => ("channel.empty", json!({ "channel": name })),
        (Subject::User(id), true) => ("user.online", json!({ "id": id })),
        (Subject::User(id), false) => {
            let data = match event.last_active {
                Some(time) => json!({ "id": id, "last_active": time }),
                None => json!({ "id": id }),
            };
            ("user.offline", data)
        }
    };
    json!({ "type": r#type, "timestamp": event.timestamp, "data": data })
}

impl Webhooks {
    pub fn new(settings: WebhookSettings, telemetry: Telemetry) -> anyhow::Result<Self> {
        let client = outgoing::client().timeout(TIMEOUT).build();
        let keys = settings.keys.iter();
        let keys = keys.map(|key| hmac::Key::new(hmac::HMAC_SHA256, key));
        Ok(Self {
            url: settings.url,
            keys: keys.collect(),
            client: client.context("cannot create the HTTP client for webhooks")?,
            log: Throttle::new(LOG_INTERVAL),
            telemetry,
            delivered: Counter::default(),
            failed: Counter::default(),
        })
    }

    /// Sends the events in one request, and waits until the backend says that it has them. Only for
    /// one thread, because it counts them.
    pub async fn send(&self, events: &[Event]) -> Result<(), Failure> {
        let call = self
            .telemetry
            .record_backend_call("webhook", self.request(events));
        let result = call.await;
        if let Err(Failure { cause, .. }) = &result
            && let Some(not_logged) = self.log.pass()
        {
            warn!(%cause, not_logged, "the backend did not take events");
        }
        let counter = match &result {
            Ok(()) => &self.delivered,
            Err(_) => &self.failed,
        };
        counter.add(events.len() as u64);
        result
    }

    async fn request(&self, events: &[Event]) -> Result<(), Failure> {
        let body = batch(events, Timestamp::now()).to_string().into_bytes();
        let id = format!("msg_{}", Uuid::new_v4().simple());
        let timestamp = unix_seconds();
        let signature = signature::sign(&self.keys, &id, timestamp, &body);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (name, value) in [
            ("webhook-id", Some(id)),
            ("webhook-timestamp", Some(timestamp.to_string())),
            ("webhook-signature", Some(signature)),
            ("traceparent", current_traceparent()),
        ] {
            if let Some(value) = value.and_then(|value| value.parse().ok()) {
                headers.insert(name, value);
            }
        }
        let request = self.client.post(self.url.clone()).headers(headers);
        let response = request.body(body).send().await.map_err(|error| Failure {
            cause: RequestError::from(error).into(),
            retry_after: None,
        })?;
        let status = response.status();
        let retry_after = retry_after(&response);
        // Only then the connection can be used again. The status says everything.
        let _ = outgoing::read_body(response).await;
        if status.is_success() {
            return Ok(());
        }
        Err(Failure {
            cause: Cause::Status(status),
            retry_after,
        })
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    time_until(value, Timestamp::now())
}

/// Reads what the header can say: a number of seconds, or a date.
fn time_until(value: &str, now: Timestamp) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = DateTimeParser::new().parse_timestamp(value).ok()?;
    date.duration_since(now).try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_how_long_to_wait() {
        let now = "2026-12-25T12:00:00Z".parse().unwrap();
        for (value, seconds) in [
            ("120", Some(120)),
            ("Fri, 25 Dec 2026 12:01:00 GMT", Some(60)),
            ("Fri, 25 Dec 2026 11:59:00 GMT", None),
            ("-1", None),
            ("later", None),
        ] {
            assert_eq!(
                time_until(value, now),
                seconds.map(Duration::from_secs),
                "{value}"
            );
        }
    }

    #[test]
    fn events_have_the_form_of_standard_webhooks() {
        let timestamp = Timestamp::from_millisecond(1_798_201_662_345).unwrap();
        let event = |subject, is_there| Event {
            subject,
            is_there,
            timestamp,
            last_active: Some(1_798_201_600),
        };
        let channel = Subject::Channel("chat:1".into());
        let robot = Subject::User("robot-7".into());
        let events = [
            event(channel.clone(), true),
            event(channel, false),
            event(robot.clone(), true),
            event(robot, false),
        ];
        let time = "2026-12-25T12:27:42.345Z";
        let message =
            |r#type: &str, data: Value| json!({ "type": r#type, "timestamp": time, "data": data });
        let expected = json!({
            "type": "batch",
            "timestamp": time,
            "data": { "events": [
                message("channel.occupied", json!({ "channel": "chat:1" })),
                message("channel.empty", json!({ "channel": "chat:1" })),
                message("user.online", json!({ "id": "robot-7" })),
                message("user.offline", json!({ "id": "robot-7", "last_active": 1_798_201_600 })),
            ] },
        });
        assert_eq!(batch(&events, timestamp), expected);
    }
}
