//! Decides which requests reach a handler.

use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, header},
    middleware::Next,
    response::Response,
};
use sha2::{Digest, Sha256};
use tokio::{sync::Semaphore, time::timeout};
use tracing::warn;

use super::{Api, error::ApiError};
use crate::{
    config::{ApiKey, SecretHash},
    rate::RateLimiter,
};

/// Covers reading the body too, so slow clients cannot keep request slots.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const OPEN_REQUESTS_RETRY_AFTER: Duration = Duration::from_secs(1);

pub struct Admission {
    request_slots: Semaphore,
    credentials: HashMap<SecretHash, Credential>,
}

struct Credential {
    api_key: Arc<ApiKey>,
    limiter: RateLimiter,
    /// Half of the node's slots, so that no API key can take them all from the others.
    request_slots: Semaphore,
}

impl Admission {
    pub fn new(api_keys: Vec<ApiKey>, max_concurrent_requests: u32) -> Self {
        let slots = max_concurrent_requests as usize;
        let credentials = api_keys.into_iter().map(|api_key| {
            let credential = Credential {
                limiter: RateLimiter::new(api_key.requests_per_second),
                request_slots: Semaphore::new(slots.div_ceil(2)),
                api_key: Arc::new(api_key),
            };
            (credential.api_key.secret_sha256, credential)
        });
        Self {
            request_slots: Semaphore::new(slots),
            credentials: credentials.collect(),
        }
    }

    /// The time of the lookup depends only on the hash of what was sent. An attacker cannot
    /// steer that hash towards a known one, so the time tells nothing about a secret.
    fn authenticate(&self, headers: &HeaderMap) -> Option<&Credential> {
        let authorization = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, secret) = authorization.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Bearer") {
            return None;
        }
        let hash: SecretHash = Sha256::digest(secret.trim()).into();
        self.credentials.get(&hash)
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
    let _slot = admission
        .request_slots
        .try_acquire()
        .map_err(|_| ApiError::unavailable("too many requests are running"))?;
    let credential = admission
        .authenticate(request.headers())
        .ok_or_else(ApiError::unauthorized)?;
    let _key_slot = credential.request_slots.try_acquire().map_err(|_| {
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
    timeout(REQUEST_TIMEOUT, next.run(request))
        .await
        .map_err(|_| {
            warn!("a request took too long");
            ApiError::unavailable("the request took too long")
        })
}
