use std::{cell::OnceCell, time::Duration};

use anyhow::Context;
use axum::http::{HeaderValue, header::CONTENT_TYPE};
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use tracing::warn;

use super::{
    answer::{self, Answer, Invalid},
    headers::ClientHeaders,
    question::Question,
};
use crate::{
    codes::{ClientError, Refusal},
    config::EndpointSettings,
    outgoing::{self, RequestError, Throttle},
    telemetry::{Telemetry, current_traceparent},
};

/// Some servers close a connection that was idle for 5 seconds. A request that is sent at that
/// moment fails, and cannot be repeated, because the backend may have seen it.
const MAX_IDLE_TIME: Duration = Duration::from_secs(4);

const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Where the backend answers one kind of question.
pub struct Endpoint {
    /// Names the kind in the log.
    event: &'static str,
    pub settings: EndpointSettings,
    /// For the requests in progress. Who waits for one gets it in the order in which they came.
    turns: Semaphore,
    log: Throttle,
    telemetry: Telemetry,
}

/// The backend did not decide, for a reason that is in the log. It may do so later.
#[derive(Debug)]
pub struct Unavailable;

impl From<Unavailable> for Refusal {
    fn from(_: Unavailable) -> Self {
        ClientError::INTERNAL.into()
    }
}

/// Why there is no answer. It is logged, so it contains no URL, no headers and no contents.
#[derive(Debug, thiserror::Error)]
enum Cause {
    #[error("too many other requests were in progress")]
    NoTurn,
    #[error("no answer in time")]
    Timeout,
    #[error("unexpected status {0}")]
    Status(StatusCode),
    #[error("an invalid answer: {0}")]
    Invalid(String),
    #[error(transparent)]
    Request(#[from] RequestError),
}

impl From<reqwest::Error> for Cause {
    fn from(error: reqwest::Error) -> Self {
        Self::Request(error.into())
    }
}

impl From<Invalid> for Cause {
    fn from(Invalid(hint): Invalid) -> Self {
        Self::Invalid(hint)
    }
}

impl Endpoint {
    pub fn new(
        event: &'static str,
        settings: EndpointSettings,
        telemetry: Telemetry,
    ) -> anyhow::Result<Self> {
        // Finds out at startup if there can be none.
        http_client().context("cannot create the HTTP client")?;
        Ok(Self {
            event,
            turns: Semaphore::new(settings.max_requests_in_progress.get() as usize),
            settings,
            log: Throttle::new(LOG_INTERVAL),
            telemetry,
        })
    }

    /// Asks the backend as soon as there is a turn, and waits for the answer.
    pub async fn ask<T: DeserializeOwned>(
        &self,
        headers: &ClientHeaders,
        question: &Question<'_>,
    ) -> Result<Answer<T>, Unavailable> {
        let deadline = Instant::now() + self.settings.timeout;
        let exchange = async {
            let turn = timeout_at(deadline, self.turns.acquire()).await;
            let _turn = turn.map_err(|_| Cause::NoTurn)?;
            let answer = timeout_at(deadline, self.send(headers, question)).await;
            answer.map_err(|_| Cause::Timeout)?
        };
        let call = self.telemetry.record_backend_call(self.event, exchange);
        call.await.map_err(|cause| {
            if let Some(not_logged) = self.log.pass() {
                let event = self.event;
                warn!(event, %cause, not_logged, "the backend did not answer a question");
            }
            Unavailable
        })
    }

    async fn send<T: DeserializeOwned>(
        &self,
        headers: &ClientHeaders,
        question: &Question<'_>,
    ) -> Result<Answer<T>, Cause> {
        let mut all_headers = self.settings.headers.clone();
        headers.pass_on(&self.settings, &mut all_headers);
        all_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(trace) = current_traceparent().and_then(|trace| trace.parse().ok()) {
            all_headers.insert("traceparent", trace);
        }
        let request = http_client()?
            .post(self.settings.url.clone())
            .headers(all_headers)
            .json(question);
        let response = request.send().await?;
        let status = response.status();
        match status {
            StatusCode::OK => Ok(answer::read(&outgoing::read_body(response).await?)?),
            // Web frameworks refuse a request in this way, before the code of the app can answer.
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Ok(Err(ClientError::PERMISSION_DENIED.into()))
            }
            _ => Err(Cause::Status(status)),
        }
    }
}

/// Returns the client of this thread.
///
/// The runtime of the thread that opened a connection has to move all data on it. With a common
/// client, a shard would wait for others that are busy.
fn http_client() -> reqwest::Result<Client> {
    thread_local! {
        static CLIENT: OnceCell<Client> = const { OnceCell::new() };
    }
    CLIENT.with(|client| {
        if let Some(client) = client.get() {
            return Ok(client.clone());
        }
        let new = outgoing::client()
            .pool_idle_timeout(MAX_IDLE_TIME)
            .build()?;
        Ok(client.get_or_init(|| new).clone())
    })
}
