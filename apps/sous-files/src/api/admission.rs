//! Decides which requests reach a handler.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::{Body, HttpBody},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use bytes::Bytes;
use hyper::body::{Frame, SizeHint};
use kitchen_config::SecretHash;
use sha2::{Digest, Sha256};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit},
    time::timeout,
};
use tracing::warn;
use url::form_urlencoded;

use super::{Api, error::ApiError, id::Id};
use crate::{config::ApiKey, rate::RateLimiter};

/// Covers reading the body too, so slow clients cannot keep request slots.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const OPEN_REQUESTS_RETRY_AFTER: Duration = Duration::from_secs(1);

/// Lists that one API key can read at a time. They read many more rows than other requests, and
/// must leave most connections of the database to those.
pub const OPEN_LISTS: usize = 4;

pub struct Admission {
    request_slots: Arc<Semaphore>,
    /// Half of them, so that the senders of bucket events leave the others to the API.
    event_slots: Semaphore,
    credentials: HashMap<SecretHash, Credential>,
}

struct Credential {
    api_key: Arc<ApiKey>,
    limiter: RateLimiter,
    /// Half of the node's slots, so that no API key can take them all from the others.
    request_slots: Arc<Semaphore>,
    list_slots: Semaphore,
}

impl Admission {
    pub fn new(api_keys: Vec<ApiKey>, max_concurrent_requests: u32) -> Self {
        let slots = max_concurrent_requests as usize;
        let credentials = api_keys.into_iter().map(|api_key| {
            let credential = Credential {
                limiter: RateLimiter::new(api_key.requests_per_second),
                request_slots: Arc::new(Semaphore::new(slots.div_ceil(2))),
                list_slots: Semaphore::new(OPEN_LISTS),
                api_key: Arc::new(api_key),
            };
            (credential.api_key.secret_sha256, credential)
        });
        Self {
            request_slots: Arc::new(Semaphore::new(slots)),
            event_slots: Semaphore::new(slots.div_ceil(2)),
            credentials: credentials.collect(),
        }
    }

    fn take_slot(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        Arc::clone(&self.request_slots)
            .try_acquire_owned()
            .map_err(|_| ApiError::unavailable("too many requests are running"))
    }

    /// To keep while a list is read from the database.
    pub fn take_list_slot(&self, api_key: &ApiKey) -> Result<SemaphorePermit<'_>, ApiError> {
        let credential = &self.credentials[&api_key.secret_sha256];
        credential.list_slots.try_acquire().map_err(|_| {
            ApiError::too_many(
                "rate_limited",
                "this API key reads too many lists at a time",
                OPEN_REQUESTS_RETRY_AFTER,
            )
        })
    }

    /// The time of the lookup depends only on the hash of what was sent. An attacker cannot
    /// steer that hash towards a known one, so the time tells nothing about a secret.
    fn authenticate(&self, headers: &HeaderMap) -> Option<&Credential> {
        self.credentials.get(&hash(credentials(headers, "Bearer")?))
    }
}

/// Runs a request that finds a free slot, has a known API key and is within the limits of
/// that key. The handler gets the key as an `Extension<Arc<ApiKey>>`.
pub async fn admit(
    State(api): State<Arc<Api>>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let admission = &api.admission;
    let slot = admission.take_slot()?;
    let credential = admission.authenticate(request.headers()).ok_or_else(|| {
        ApiError::unauthorized("send a known API key as Authorization: Bearer <key>")
    })?;
    let key_slot = Arc::clone(&credential.request_slots)
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::too_many(
                "rate_limited",
                "this API key has too many open requests",
                OPEN_REQUESTS_RETRY_AFTER,
            )
        })?;
    if credential.limiter.take(1) == 0 {
        return Err(ApiError::too_many(
            "rate_limited",
            "this API key sends too many requests",
            credential.limiter.retry_after(),
        ));
    }
    request
        .extensions_mut()
        .insert(Arc::clone(&credential.api_key));
    let response = run(request, next).await?;
    Ok(response.map(|body| {
        Body::new(AnswerWithSlots {
            body,
            slots: Some([slot, key_slot]),
        })
    }))
}

/// Runs a request that finds a free slot and has the event token of its bucket. The answers to
/// others do not tell whether the bucket exists or accepts events.
pub async fn admit_sender(
    State(api): State<Arc<Api>>,
    Id(alias): Id,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let _slot = api.admission.take_slot()?;
    let Some(token) = event_token(&request) else {
        let error = ApiError::unauthorized("send the event token of this bucket");
        let mut response = error.into_response();
        // SNS sends the password in its URL only when it is asked for one.
        let scheme = HeaderValue::from_static("Basic realm=\"bucket events\"");
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, scheme);
        return Ok(response);
    };
    let token_sha256 = Some(hash(&token));
    let bucket = api.buckets.get(&alias);
    if bucket.is_none_or(|bucket| bucket.config.event_token_sha256 != token_sha256) {
        let message = "no bucket with this alias accepts this event token";
        return Err(ApiError::not_found(message));
    }
    let _event_slot = api.admission.event_slots.try_acquire().map_err(|_| {
        ApiError::too_many(
            "rate_limited",
            "the senders of bucket events have too many open requests",
            OPEN_REQUESTS_RETRY_AFTER,
        )
    })?;
    run(request, next).await
}

async fn run(request: Request, next: Next) -> Result<Response, ApiError> {
    timeout(REQUEST_TIMEOUT, next.run(request))
        .await
        .map_err(|_| {
            warn!("a request took too long");
            ApiError::unavailable("the request took too long")
        })
}

/// Keeps the slots of a request until its answer is sent or dropped. That with the parts of a
/// large file has half a megabyte, and a client may read it slowly.
///
/// This needs a body that knows its last bytes, as JSON does. With a stream, the slots would
/// be free once the last bytes are read, not when they are sent.
struct AnswerWithSlots {
    body: Body,
    /// Go with the last bytes, which are sent after all others.
    slots: Option<[OwnedSemaphorePermit; 2]>,
}

impl HttpBody for AnswerWithSlots {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(context);
        frame.map_ok(|frame| {
            frame.map_data(|bytes| {
                if self.body.is_end_stream()
                    && let Some(slots) = self.slots.take()
                {
                    Bytes::from_owner(LastBytes {
                        bytes,
                        _slots: slots,
                    })
                } else {
                    bytes
                }
            })
        })
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The end of an answer, which waits to be sent.
struct LastBytes {
    bytes: Bytes,
    _slots: [OwnedSemaphorePermit; 2],
}

impl AsRef<[u8]> for LastBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Senders that cannot set headers have the token in the query or, as a password, in front of
/// the host. The query comes first, because Google and Azure can send a header of their own.
fn event_token(request: &Request) -> Option<String> {
    let query = request.uri().query().unwrap_or_default();
    let mut parameters = form_urlencoded::parse(query.as_bytes());
    if let Some((_, token)) = parameters.find(|(name, _)| name == "token") {
        return Some(token.into_owned());
    }
    let headers = request.headers();
    if let Some(token) = credentials(headers, "Bearer") {
        return Some(token.to_owned());
    }
    let user = BASE64_STANDARD
        .decode(credentials(headers, "Basic")?)
        .ok()?;
    let (_, password) = str::from_utf8(&user).ok()?.split_once(':')?;
    Some(password.to_owned())
}

/// The part of the `Authorization` header that follows this scheme.
fn credentials<'a>(headers: &'a HeaderMap, expected_scheme: &str) -> Option<&'a str> {
    let authorization = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, credentials) = authorization.split_once(' ')?;
    let is_expected = scheme.eq_ignore_ascii_case(expected_scheme);
    is_expected.then(|| credentials.trim())
}

fn hash(secret: &str) -> SecretHash {
    Sha256::digest(secret).into()
}
