//! Tells the backend of the app what has happened, in signed requests as Standard Webhooks describes
//! them.

use std::time::Duration;

use anyhow::Context;
use axum::http::header::RETRY_AFTER;
use jiff::Timestamp;
use kitchen_http::Throttle;
use kitchen_webhooks::{SigningKeys, parse_retry_after};
use reqwest::{Client, Response, Url};
use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use crate::{
    config::WebhookSettings,
    node::{Counter, Event, Subject},
    outgoing::{self, RequestError},
    telemetry::Telemetry,
};

/// Time for the answer.
const TIMEOUT: Duration = Duration::from_secs(15);

const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Where the backend learns what has happened.
pub struct Webhooks {
    url: Url,
    keys: SigningKeys,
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
    cause: RequestError,
    /// How long the backend asks to wait.
    pub retry_after: Option<Duration>,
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
        Ok(Self {
            url: settings.url,
            keys: settings.keys,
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
        let now = Timestamp::now();
        let body = batch(events, now).to_string().into_bytes();
        let id = format!("msg_{}", Uuid::new_v4().simple());
        let timestamp = now.as_second();
        let signature = self.keys.sign(&id, timestamp, &body);
        let request = self
            .client
            .post(self.url.clone())
            .headers(outgoing::json_headers())
            .header("webhook-id", id)
            .header("webhook-timestamp", timestamp)
            .header("webhook-signature", signature)
            .body(body);
        let response = request.send().await.map_err(|error| Failure {
            cause: error.into(),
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
            cause: RequestError::Status(status),
            retry_after,
        })
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(value, Timestamp::now())
}

#[cfg(test)]
mod tests {
    use super::*;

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
