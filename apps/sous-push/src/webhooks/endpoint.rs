//! One request to a webhook, as Standard Webhooks describes it.

use std::{sync::Arc, time::Duration};

use jiff::Timestamp;
use kitchen_telemetry::current_traceparent;
use kitchen_webhooks::parse_retry_after;
use opentelemetry::{
    KeyValue,
    context::FutureExt,
    trace::{SpanKind, Status, TraceContextExt},
};
use reqwest::{
    Response, StatusCode,
    header::{CONTENT_TYPE, RETRY_AFTER, USER_AGENT},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use super::{EventBatch, EventsEnd, retry::wait_after};
use crate::{
    config::WebhookConfig,
    model::{millis, now},
    outage::OutageLog,
    telemetry::Metrics,
};

/// Covers a whole try, from connecting to the end of the answer.
const TRY_TIMEOUT: Duration = Duration::from_secs(15);

const SENDER: &str = concat!("sous-push/", env!("CARGO_PKG_VERSION"));

/// A connection is used again only after its answer was read to the end. Beyond this size, a new one
/// is cheaper.
const MAX_DISCARDED_BYTES: usize = 64 * 1024;

pub struct Endpoint {
    config: WebhookConfig,
    /// It must not follow redirects.
    client: reqwest::Client,
    metrics: Metrics,
    outage_log: OutageLog,
}

/// Why the receiver does not have a batch.
struct Failure {
    /// Callers of the API see it, so it never quotes the URL or the answer.
    error: Box<str>,
    retry_after: Option<Duration>,
}

impl Endpoint {
    pub fn new(config: WebhookConfig, client: reqwest::Client, metrics: Metrics) -> Self {
        Self {
            outage_log: OutageLog::new(format!("the webhook {}", config.name)),
            config,
            client,
            metrics,
        }
    }

    /// Makes one try. At `abort` it gives the batch back, although the receiver may have it then.
    pub async fn send(&self, batch: &EventBatch, abort: &CancellationToken) -> EventsEnd {
        let context = self.metrics.span("webhook", SpanKind::Client);
        let started_at = Instant::now();
        let answer = tokio::select! {
            answer = self.request(batch).with_context(context.clone()) => answer,
            () = abort.cancelled() => return EventsEnd::GivenBack,
        };
        let duration = started_at.elapsed();

        let webhook = &*self.config.name;
        let EventBatch { id, tries, .. } = batch;
        let (outcome, end) = match answer {
            Ok(status) => {
                self.outage_log.record_success();
                let status = status.as_u16();
                debug!(%id, webhook, tries, status, "sent an event batch");
                ("delivered", EventsEnd::Delivered)
            }
            Err(Failure { error, retry_after }) => {
                self.outage_log.record_failure(&error);
                context.span().set_status(Status::error(error.to_string()));
                if let Some(wait) = wait_after(*tries, retry_after) {
                    debug!(%id, webhook, tries, error, ?wait, "could not send an event batch");
                    let due_at = now() + millis(wait);
                    ("later", EventsEnd::Later { due_at, error })
                } else {
                    error!(%id, webhook, tries, error, "gave up on an event batch");
                    ("failed", EventsEnd::Failed { error })
                }
            }
        };
        context.span().set_attributes([
            KeyValue::new("webhook", Arc::clone(&self.config.name)),
            KeyValue::new("outcome", outcome),
        ]);
        self.metrics
            .webhook_answered(webhook, outcome, batch.count, duration);
        end
    }

    async fn request(&self, batch: &EventBatch) -> Result<StatusCode, Failure> {
        let id = batch.id.to_string();
        let timestamp = Timestamp::now().as_second();
        let signature = self.config.keys.sign(&id, timestamp, &batch.body);
        let mut request = self
            .client
            .post(self.config.url.clone())
            .timeout(TRY_TIMEOUT)
            .header(USER_AGENT, SENDER)
            .header(CONTENT_TYPE, "application/json")
            .header("webhook-id", id)
            .header("webhook-timestamp", timestamp)
            .header("webhook-signature", signature)
            .body(batch.body.clone());
        if let Some(traceparent) = current_traceparent() {
            request = request.header("traceparent", traceparent);
        }
        let response = request.send().await.map_err(|error| Failure {
            error: cause_of(&error).into(),
            retry_after: None,
        })?;

        let status = response.status();
        let retry_after = retry_after(&response);
        discard_body(response).await;
        if status.is_success() {
            return Ok(status);
        }
        Err(Failure {
            error: format!("status {}", status.as_u16()).into(),
            retry_after,
        })
    }
}

/// The text of the error itself can have the URL, which may hold a secret.
fn cause_of(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_dns() {
        "cannot resolve the host"
    } else if error.is_connect() {
        "cannot connect"
    } else {
        "the connection failed"
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    let is_overloaded = matches!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    );
    if !is_overloaded {
        return None;
    }
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(value, Timestamp::now())
}

/// The status alone decides, so it does not matter when the body cannot be read.
async fn discard_body(mut response: Response) {
    let mut discarded = 0;
    while discarded < MAX_DISCARDED_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => discarded += chunk.len(),
            Ok(None) | Err(_) => return,
        }
    }
}
