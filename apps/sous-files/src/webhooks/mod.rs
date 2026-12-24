//! Delivers recorded events to the configured endpoint. `docs/webhooks.md` describes the
//! contract with the receiver.

mod payload;
mod retry;
mod signature;
#[cfg(test)]
mod tests;

use std::{sync::Arc, time::Duration};

use jiff::Timestamp;
use reqwest::{
    Response, StatusCode,
    header::{CONTENT_TYPE, RETRY_AFTER, USER_AGENT},
};
use tracing::{error, info, warn};

use crate::{
    config::WebhookConfig,
    model::Delivery,
    store::Leased,
    telemetry::{Outcome, Telemetry, Work, current_traceparent},
    worker::{self, LeaseKeeper, Shutdown},
};

pub use payload::{file_ready, job_events, upload_event};

/// Covers a whole try, from connecting to the end of the answer.
const TRY_TIMEOUT: Duration = Duration::from_secs(15);

const SENDER: &str = concat!("sous-files/", env!("CARGO_PKG_VERSION"));

/// A connection is reused only after its answer was read to the end. Beyond this size a
/// new connection is cheaper.
const MAX_DISCARDED_BYTES: usize = 64 * 1024;

/// Delivers events until the shutdown. `http` must not follow redirects.
pub async fn run(
    keeper: LeaseKeeper,
    config: WebhookConfig,
    http: reqwest::Client,
    telemetry: Telemetry,
    shutdown: Shutdown,
) {
    let store = keeper.store.clone();
    let lease_duration = keeper.duration;
    let concurrency = config.max_concurrent_deliveries as usize;
    let endpoint = Arc::new(Endpoint { config, http });
    worker::run(
        "webhooks",
        concurrency,
        Arc::clone(&store.deliveries_wanted),
        shutdown,
        // Borrowing here would make the future of this function not `Send`.
        async move |limit| store.take_deliveries(limit, lease_duration).await,
        |delivery| {
            let traceparent = delivery.item.traceparent.clone();
            let delivery = deliver(keeper.clone(), Arc::clone(&endpoint), delivery);
            telemetry
                .clone()
                .record_work(Work::Delivery, traceparent, delivery)
        },
    )
    .await;
}

/// Makes one try and records its outcome.
async fn deliver(
    keeper: LeaseKeeper,
    endpoint: Arc<Endpoint>,
    delivery: Leased<Delivery>,
) -> Outcome {
    let Leased { lease, item } = delivery;
    let tries = item.tries;
    let Some(answer) = keeper.hold(&lease, endpoint.send(item)).await else {
        return Err("interrupted");
    };
    let next_try_at = answer.as_ref().err().and_then(|failure| {
        let delay = retry::delay_after(tries, failure.retry_after)?;
        Some(Timestamp::now() + delay)
    });
    let recorded = match &answer {
        Ok(_) => keeper.store.record_delivered(&lease).await,
        Err(Failure { reason, .. }) => {
            keeper
                .store
                .record_undelivered(&lease, reason.clone(), next_try_at)
                .await
        }
    };
    match recorded {
        Ok(true) => {}
        Ok(false) => {
            warn!(event_id = lease.id, "dropped the result of a lost delivery");
            return Err("unrecorded");
        }
        // The event becomes due again when the lease ends.
        Err(error) => {
            warn!(event_id = lease.id, %error, "cannot record the result of a delivery");
            return Err("unrecorded");
        }
    }
    match (answer, next_try_at) {
        (Ok(status), _) => {
            info!(
                event_id = lease.id,
                tries,
                status = status.as_u16(),
                "delivered an event"
            );
            Ok("delivered")
        }
        (Err(Failure { reason, .. }), Some(next_try_at)) => {
            warn!(event_id = lease.id, tries, reason, %next_try_at, "could not deliver an event");
            Err("undelivered")
        }
        (Err(Failure { reason, .. }), None) => {
            error!(event_id = lease.id, tries, reason, "gave up on an event");
            Err("failed")
        }
    }
}

struct Endpoint {
    config: WebhookConfig,
    http: reqwest::Client,
}

/// Why the endpoint did not accept an event.
struct Failure {
    /// Shown to API clients, so it never quotes the URL or the answer.
    reason: String,
    retry_after: Option<Duration>,
}

impl Endpoint {
    async fn send(&self, delivery: Delivery) -> Result<StatusCode, Failure> {
        let timestamp = Timestamp::now().as_second();
        let signature = signature::sign(
            &self.config.keys,
            &delivery.event_id,
            timestamp,
            &delivery.payload,
        );
        let mut request = self
            .http
            .post(self.config.url.clone())
            .timeout(TRY_TIMEOUT)
            .header(USER_AGENT, SENDER)
            .header(CONTENT_TYPE, "application/json")
            .header("webhook-id", delivery.event_id)
            .header("webhook-timestamp", timestamp)
            .header("webhook-signature", signature)
            .body(delivery.payload);
        if let Some(traceparent) = current_traceparent().or(delivery.traceparent) {
            request = request.header("traceparent", traceparent);
        }
        let response = request.send().await.map_err(|error| Failure {
            reason: transport_reason(&error).to_owned(),
            retry_after: None,
        })?;

        let status = response.status();
        let retry_after = retry_after(&response);
        discard_body(response).await;
        if status.is_success() {
            return Ok(status);
        }
        Err(Failure {
            reason: format!("status {}", status.as_u16()),
            retry_after,
        })
    }
}

fn transport_reason(error: &reqwest::Error) -> &'static str {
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
    retry::parse_retry_after(value, Timestamp::now())
}

/// The status decides the outcome, so a failure to read the body does not matter.
async fn discard_body(mut response: Response) {
    let mut discarded = 0;
    while discarded < MAX_DISCARDED_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => discarded += chunk.len(),
            Ok(None) | Err(_) => return,
        }
    }
}
