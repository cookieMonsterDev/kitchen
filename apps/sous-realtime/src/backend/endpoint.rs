use std::{cell::OnceCell, time::Duration};

use anyhow::Context;
use kitchen_http::Throttle;
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use tracing::warn;

use super::{
    answer::{self, Answer},
    headers::ClientHeaders,
    question::Question,
};
use crate::{
    codes::{ClientError, Refusal},
    config::EndpointSettings,
    outgoing::{self, RequestError},
    telemetry::Telemetry,
};

/// Some servers close a connection that was idle for 5 seconds. A request that is sent at that
/// moment fails, and cannot be repeated, because the backend may have seen it.
const MAX_IDLE_TIME: Duration = Duration::from_secs(4);

const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Whether the backend refuses with this status.
pub type Refuses = fn(StatusCode) -> bool;

/// Where the backend answers one kind of question.
pub struct Endpoint {
    /// Names the kind in the telemetry.
    method: &'static str,
    refuses: Refuses,
    pub settings: EndpointSettings,
    /// For the requests in progress. Who waits for one gets it in the order in which they came.
    turns: Semaphore,
    log: Throttle,
    telemetry: Telemetry,
}

/// Why there is no answer. It is logged, so it contains no URL, no headers and no contents.
#[derive(Debug, thiserror::Error)]
enum Cause {
    #[error("too many other requests were in progress")]
    NoTurn,
    #[error("no answer in time")]
    Timeout,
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

impl Endpoint {
    pub fn new(
        method: &'static str,
        refuses: Refuses,
        settings: EndpointSettings,
        telemetry: Telemetry,
    ) -> anyhow::Result<Self> {
        // Finds out at startup if there can be none.
        http_client().context("cannot create the HTTP client")?;
        Ok(Self {
            method,
            refuses,
            turns: Semaphore::new(settings.max_requests_in_progress.get() as usize),
            settings,
            log: Throttle::new(LOG_INTERVAL),
            telemetry,
        })
    }

    /// Asks the backend as soon as there is a turn, and waits for the answer. Fails when the backend
    /// did not decide, for a reason that is in the log. It may do so later.
    pub async fn ask<T: DeserializeOwned>(
        &self,
        headers: &ClientHeaders,
        question: &Question<'_>,
    ) -> Result<Answer<T>, Refusal> {
        let deadline = Instant::now() + self.settings.timeout;
        let exchange = async {
            let turn = timeout_at(deadline, self.turns.acquire()).await;
            let _turn = turn.map_err(|_| Cause::NoTurn)?;
            let answer = timeout_at(deadline, self.send(headers, question)).await;
            answer.map_err(|_| Cause::Timeout)?
        };
        let call = self.telemetry.record_backend_call(self.method, exchange);
        call.await.map_err(|cause| {
            if let Some(not_logged) = self.log.pass() {
                let method = self.method;
                warn!(method, %cause, not_logged, "the backend did not answer a question");
            }
            ClientError::INTERNAL.into()
        })
    }

    async fn send<T: DeserializeOwned>(
        &self,
        headers: &ClientHeaders,
        question: &Question<'_>,
    ) -> Result<Answer<T>, Cause> {
        let client = http_client()?;
        let request = client.post(self.settings.url.clone()).json(question);
        let mut request = request.build()?;
        let all_headers = request.headers_mut();
        all_headers.extend(self.settings.headers.clone());
        headers.pass_on(&self.settings, all_headers);
        all_headers.extend(outgoing::json_headers());
        let response = client.execute(request).await?;
        let status = response.status();
        if (self.refuses)(status) {
            return Ok(Err(ClientError::PERMISSION_DENIED.into()));
        }
        if status != StatusCode::OK {
            return Err(RequestError::Status(status).into());
        }
        answer::read(&outgoing::read_body(response).await?).map_err(Cause::Invalid)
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
