//! Asks the backend of the app what clients may do.

mod answer;
mod endpoint;
mod headers;
mod question;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};

use axum::http::{HeaderMap, HeaderName, StatusCode};
use bytes::Bytes;
use serde::{Deserialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    access::{Admission, Extension, Grant, is_over},
    codes::{ClientError, Disconnect, Refusal},
    config::{BackendSettings, EndpointSettings},
    node::PublishOptions,
    protocol::{ConnectRequest, Encoding, PublishRequest, RpcRequest, SubscribeRequest},
    telemetry::Telemetry,
};
use answer::{Answer, ConnectResult, RefreshResult, RpcResult};
use endpoint::{Endpoint, Refuses};
pub use headers::ClientHeaders;
use question::Question;

/// Every question fails with the error 100 when the backend does not decide, for example because it
/// is down. Whoever asks can then try again later.
pub struct Backend {
    connect: Option<Endpoint>,
    refresh: Option<Endpoint>,
    subscribe: Option<Endpoint>,
    sub_refresh: Option<Endpoint>,
    publish: Option<Endpoint>,
    rpc: Option<Endpoint>,
    /// The headers of the HTTP request that any question needs.
    request_headers: HashSet<HeaderName>,
    /// Those that questions after `connect` need.
    later_request_headers: HashSet<HeaderName>,
    later_claimed_headers: HashSet<HeaderName>,
}

/// What the backend learns about the client with every question.
pub struct Caller<'a> {
    pub client: Uuid,
    pub user: &'a str,
    pub meta: Bytes,
    pub transport: &'static str,
    pub encoding: Encoding,
    /// From [`Backend::headers_to_keep`], and after `connect` from [`Backend::keep_after_connect`].
    pub headers: ClientHeaders,
}

/// Lets a client publish.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(try_from = "answer::PublishFields")]
pub struct PublishGrant {
    /// Replaces what the client sent.
    pub data: Option<Bytes>,
    pub tags: BTreeMap<String, String>,
    pub options: PublishOptions,
}

/// Whether something that is about to end gets more time.
#[derive(Debug, PartialEq, Eq)]
pub enum Renewal {
    Extended(Extension),
    /// It ends now, whatever the backend said instead of a time.
    Over,
    /// The backend did not decide. What it has allowed stays, and it should be asked again in about
    /// a minute.
    Unknown,
}

impl Backend {
    pub fn new(settings: BackendSettings, telemetry: &Telemetry) -> anyhow::Result<Self> {
        let endpoint = |method, refuses: Refuses, settings: Option<EndpointSettings>| {
            settings
                .map(|settings| Endpoint::new(method, refuses, settings, telemetry.clone()))
                .transpose()
        };
        let connect = endpoint("connect", refuses, settings.connect)?;
        let refresh = endpoint("refresh", refuses_more_time, settings.refresh)?;
        let subscribe = endpoint("subscribe", refuses, settings.subscribe)?;
        let sub_refresh = endpoint("sub_refresh", refuses_more_time, settings.sub_refresh)?;
        let publish = endpoint("publish", refuses, settings.publish)?;
        let rpc = endpoint("rpc", refuses, settings.rpc)?;

        let later = [&refresh, &subscribe, &sub_refresh, &publish, &rpc];
        let later_request_headers = header_names(&later, |settings| &settings.forward_headers);
        let connect_headers = header_names(&[&connect], |settings| &settings.forward_headers);
        Ok(Self {
            request_headers: &connect_headers | &later_request_headers,
            later_request_headers,
            later_claimed_headers: header_names(&later, |settings| {
                &settings.forward_claimed_headers
            }),
            connect,
            refresh,
            subscribe,
            sub_refresh,
            publish,
            rpc,
        })
    }

    /// Whether it decides which clients without a token may connect.
    pub fn admits(&self) -> bool {
        self.connect.is_some()
    }

    /// Whether it decides how long a connection lasts, so that clients do not refresh it.
    pub fn refreshes(&self) -> bool {
        self.refresh.is_some()
    }

    /// The headers of the HTTP request with which a client comes that questions will need.
    pub fn headers_to_keep(&self, request: &HeaderMap) -> ClientHeaders {
        ClientHeaders::of_request(request, &self.request_headers)
    }

    /// Prepares the headers for the questions after `connect`, whoever admitted the client: adds
    /// those that the client sent with it, and drops those that no later question needs. The rest
    /// stays in memory as long as the connection.
    pub fn keep_after_connect(&self, headers: &mut ClientHeaders, request: &ConnectRequest) {
        headers.retain_of_request(&self.later_request_headers);
        headers.claim(&request.headers, &self.later_claimed_headers);
    }

    /// The headers of the caller need only be those of its HTTP request. The time that the backend
    /// names can be over already, as that in the answer to [`Self::subscribe`].
    pub async fn connect(
        &self,
        mut caller: Caller<'_>,
        request: &ConnectRequest,
    ) -> Result<Admission, Refusal> {
        if let Some(endpoint) = &self.connect {
            let names = &endpoint.settings.forward_claimed_headers;
            caller.headers.claim(&request.headers, names);
        }
        let answer = ask(&self.connect, &caller, &request.data, |question| {
            question.user = None;
            question.name = &request.name;
            question.version = &request.version;
            question.channels = request.subs.keys().map(String::as_str).collect();
        });
        // An anonymous client has a result too, with an empty user.
        let ConnectResult(admission) = answer.await??.ok_or(Disconnect::BAD_REQUEST)?;
        Ok(admission)
    }

    /// Asks for more time for a connection.
    pub async fn refresh(&self, caller: &Caller<'_>) -> Renewal {
        match ask(&self.refresh, caller, &[], |_| {}).await {
            // The backend has to name a time here.
            Ok(Ok(Some(RefreshResult { extension, .. }))) if extension.expire_at.is_none() => {
                Renewal::Over
            }
            answer => renewal(answer),
        }
    }

    pub async fn subscribe(
        &self,
        caller: &Caller<'_>,
        request: &SubscribeRequest,
    ) -> Result<Grant, Refusal> {
        let answer = ask(&self.subscribe, caller, &request.data, |question| {
            question.channel = &request.channel;
        });
        Ok(answer.await??.unwrap_or_default())
    }

    /// Asks for more time for a subscription, and gets it without an end if the backend names none.
    pub async fn refresh_subscription(&self, caller: &Caller<'_>, channel: &str) -> Renewal {
        let answer = ask(&self.sub_refresh, caller, &[], |question| {
            question.channel = channel;
        });
        renewal(answer.await)
    }

    pub async fn publish(
        &self,
        caller: &Caller<'_>,
        request: &PublishRequest,
    ) -> Result<PublishGrant, Refusal> {
        let answer = ask(&self.publish, caller, &request.data, |question| {
            question.channel = &request.channel;
        });
        Ok(answer.await??.unwrap_or_default())
    }

    pub async fn rpc(&self, caller: &Caller<'_>, request: &RpcRequest) -> Result<Bytes, Refusal> {
        let answer = ask(&self.rpc, caller, &request.data, |question| {
            question.method = &request.method;
        });
        let RpcResult(data) = answer.await??.unwrap_or_default();
        Ok(data)
    }
}

/// Asks the endpoint, if there is one. `fill` adds what only this kind of question has.
async fn ask<'a, T: DeserializeOwned>(
    endpoint: &Option<Endpoint>,
    caller: &'a Caller<'a>,
    payload: &'a [u8],
    fill: impl FnOnce(&mut Question<'a>),
) -> Result<Answer<T>, Refusal> {
    let endpoint = endpoint.as_ref().ok_or(ClientError::NOT_AVAILABLE)?;
    let mut question = Question::new(caller, payload, &endpoint.settings)?;
    fill(&mut question);
    endpoint.ask(&caller.headers, &question).await
}

fn renewal(answer: Result<Answer<RefreshResult>, Refusal>) -> Renewal {
    match answer {
        Ok(Ok(Some(RefreshResult {
            is_expired: false,
            extension,
        }))) if !is_over(extension.expire_at) => Renewal::Extended(extension),
        Ok(_) => Renewal::Over,
        Err(_) => Renewal::Unknown,
    }
}

/// Web frameworks refuse a request in this way, before the code of the app can answer.
fn refuses(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

/// Whether the backend gives no more time. It would answer the same request like that each time, for
/// example with the way to a login page, or because it cannot read a header that the client has
/// chosen. The client would then stay for ever. Only what can be over soon does not refuse.
fn refuses_more_time(status: StatusCode) -> bool {
    let can_be_over_soon = matches!(
        status,
        StatusCode::NOT_FOUND | StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
    );
    (status.is_redirection() || status.is_client_error()) && !can_be_over_soon
}

/// The names in one of the lists of all these endpoints.
fn header_names(
    endpoints: &[&Option<Endpoint>],
    list: fn(&EndpointSettings) -> &HashSet<HeaderName>,
) -> HashSet<HeaderName> {
    let endpoints = endpoints.iter().copied().flatten();
    endpoints
        .flat_map(|endpoint| list(&endpoint.settings))
        .cloned()
        .collect()
}
