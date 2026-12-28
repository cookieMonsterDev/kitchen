//! Delivers recorded events to the configured webhooks. The webhooks guide in sous-docs
//! describes the contract with the receiver.

mod payload;
mod retry;
#[cfg(test)]
mod tests;

use std::{sync::Arc, time::Duration};

use futures_util::future::join_all;
use jiff::Timestamp;
use kitchen_webhooks::parse_retry_after;
use reqwest::{
    Response, StatusCode,
    header::{CONTENT_TYPE, RETRY_AFTER, USER_AGENT},
};
use tracing::{error, info, warn};

use crate::{
    config::WebhookConfig,
    model::Delivery,
    store::{Leased, Worker},
    telemetry::{Outcome, Telemetry, Work, current_traceparent},
    worker::{self, LeaseKeeper, Shutdown},
};

pub use payload::{completion_events, job_events, upload_event};

/// Covers a whole try, from connecting to the end of the answer.
const TRY_TIMEOUT: Duration = Duration::from_secs(15);

const SENDER: &str = concat!("sous-files/", env!("CARGO_PKG_VERSION"));

/// A connection is reused only after its answer was read to the end. Beyond this size a
/// new connection is cheaper.
const MAX_DISCARDED_BYTES: usize = 64 * 1024;

/// Delivers events until the shutdown. Each webhook has a worker of its own, so that a slow receiver
/// does not delay the events of others. `http` must not follow redirects.
pub async fn run(
    keeper: LeaseKeeper,
    webhooks: Vec<WebhookConfig>,
    http: reqwest::Client,
    telemetry: Telemetry,
    shutdown: Shutdown,
) {
    let workers = webhooks.into_iter().map(|config| {
        let scope = config.scope.clone();
        let concurrency = config.max_concurrent_deliveries as usize;
        let http = http.clone();
        let endpoint = Arc::new(Endpoint { config, http });
        let telemetry = telemetry.clone();
        let taker = keeper.clone();
        let keeper = keeper.clone();
        worker::run(
            "webhooks",
            concurrency,
            keeper.store.wanted(Worker::Deliveries(scope.clone())),
            Arc::clone(&keeper.outage_log),
            shutdown.clone(),
            async move |limit| {
                let store = &taker.store;
                store.take_deliveries(&scope, limit, taker.duration).await
            },
            move |delivery: Leased<Delivery>| {
                let traceparent = delivery.item.traceparent.clone();
                let delivery = deliver(keeper.clone(), Arc::clone(&endpoint), delivery);
                telemetry
                    .clone()
                    .record_work(Work::Delivery, traceparent, delivery)
            },
        )
    });
    join_all(workers).await;
}

/// Makes one try and records its outcome.
async fn deliver(
    keeper: LeaseKeeper,
    endpoint: Arc<Endpoint>,
    delivery: Leased<Delivery>,
) -> Outcome {
    let Leased { lease, item } = delivery;
    let tries = item.tries;
    let webhook = endpoint.config.name.as_deref();
    let Some(answer) = keeper.hold(&lease, endpoint.send(item)).await else {
        return Err("interrupted");
    };
    let answer = answer.map_err(|failure| {
        let delay = retry::delay_after(tries, failure.retry_after);
        (failure.reason, delay.map(|delay| Timestamp::now() + delay))
    });
    let store = &keeper.store;
    let recorded = match &answer {
        Ok(_) => store.record_delivered(&lease).await,
        Err((reason, next_try_at)) => {
            let reason = reason.clone();
            store.record_undelivered(&lease, reason, *next_try_at).await
        }
    };
    match recorded {
        Ok(true) => {}
        Ok(false) => {
            warn!(
                event_id = lease.id,
                webhook, "dropped the result of a lost delivery"
            );
            return Err("unrecorded");
        }
        // The event becomes due again when the lease ends.
        Err(error) => {
            warn!(event_id = lease.id, webhook, %error, "cannot record the result of a delivery");
            return Err("unrecorded");
        }
    }
    match answer {
        Ok(status) => {
            info!(
                event_id = lease.id,
                webhook,
                tries,
                status = status.as_u16(),
                "delivered an event"
            );
            Ok("delivered")
        }
        Err((reason, Some(next_try_at))) => {
            warn!(event_id = lease.id, webhook, tries, reason, %next_try_at, "could not deliver an event");
            Err("undelivered")
        }
        Err((reason, None)) => {
            error!(
                event_id = lease.id,
                webhook, tries, reason, "gave up on an event"
            );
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
        let body = delivery.payload.as_bytes();
        let signature = self.config.keys.sign(&delivery.event_id, timestamp, body);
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
    parse_retry_after(value, Timestamp::now())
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
