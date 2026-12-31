//! Decides which requests reach a handler: slots of the node, the memory for bodies, the API key, its
//! slots and its rates. Some room is only for small requests, because the urgency of a message is not
//! known before it is parsed. A refusal here does not wait for the body.

use std::{collections::HashMap, num::NonZeroU32, sync::Arc, time::Duration};

use aws_lc_rs::digest::{SHA256, digest};
use axum::{
    body::HttpBody,
    extract::{Request, State},
    http::{HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use kitchen_config::SecretHash;
use tokio::time::{Instant, timeout};
use tracing::warn;

use super::{
    Api,
    client_tokens::Client,
    cors,
    error::ApiError,
    message_request::MAX_BODY_BYTES,
    refusable_body::{RefusedBodies, Sender},
    request::BodyMemory,
    room::{Permit, Room},
    user_limits::{CountedUses, OverLimit, UserHash, UserLimits},
};
use crate::{
    config::{ApiKey, Permission},
    message::Message,
    model::now,
    rate::{Meter, Share, Taken},
};

/// Covers reading the body too, so that slow clients cannot keep slots.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const OPEN_REQUESTS_RETRY_AFTER: Duration = Duration::from_secs(1);

/// A login code, or the registration of a device.
const SMALL_REQUEST_BYTES: u64 = 16 * 1024;

/// What an app may do for each of its users.
const CLIENT_REQUESTS_PER_MINUTE: NonZeroU32 = NonZeroU32::new(60).unwrap();

pub struct Admission {
    slots: Arc<Room>,
    body_memory: Arc<Room>,
    /// Half of the slots, so that apps leave the others to the backends.
    client_slots: Arc<Room>,
    credentials: HashMap<SecretHash, Arc<Credential>>,
    user_limits: UserLimits,
    refused_bodies: RefusedBodies,
}

/// An API key with what it uses.
struct Credential {
    api_key: ApiKey,
    /// Half of those of the node, so that no key can take them all from the others.
    slots: Arc<Room>,
    requests: Option<Meter>,
    recipients: Option<Meter>,
}

impl Admission {
    pub fn new(api_keys: &[ApiKey], max_concurrent_requests: u32, body_memory: Arc<Room>) -> Self {
        let slots = max_concurrent_requests as usize;
        let credentials = api_keys.iter().map(|api_key| {
            let credential = Credential {
                api_key: api_key.clone(),
                slots: Room::new(slots.div_ceil(2)),
                requests: api_key.requests_per_second.map(per_second),
                recipients: api_key.recipients_per_second.map(per_second),
            };
            (api_key.secret_sha256, Arc::new(credential))
        });
        Self {
            slots: Room::new(slots),
            body_memory,
            client_slots: Room::new(slots.div_ceil(2)),
            credentials: credentials.collect(),
            user_limits: UserLimits::new(),
            refused_bodies: RefusedBodies::new(),
        }
    }

    /// Takes a slot, and the memory for the body when its size is known.
    fn enter(&self, request: &mut Request) -> Result<Entered, ApiError> {
        let size = request.body().size_hint().exact();
        if size.is_some_and(|size| size > MAX_BODY_BYTES as u64) {
            return Err(ApiError::body_too_large(MAX_BODY_BYTES));
        }
        let is_small = size.is_some_and(|size| size <= SMALL_REQUEST_BYTES);
        let slot = self.slots.take(1, is_small);
        let slot =
            slot.ok_or_else(|| ApiError::unavailable("the node has too many open requests"))?;
        let memory = self
            .body_memory
            .take(size.unwrap_or_default() as usize, is_small)
            .ok_or_else(ApiError::out_of_memory)?;
        request
            .extensions_mut()
            .insert(BodyMemory(Arc::new(memory)));
        Ok(Entered {
            _slot: slot,
            is_small,
        })
    }

    /// The time of the lookup depends only on the hash of what was sent. An attacker cannot steer that
    /// hash towards a known one, so the time tells nothing about a secret.
    fn authenticate(&self, headers: &HeaderMap) -> Option<&Arc<Credential>> {
        let hash = digest(&SHA256, bearer(headers)?.as_bytes());
        self.credentials.get(hash.as_ref())
    }

    /// Counts messages that are about to be stored against the limits of the API key, all or none.
    pub fn count(&self, caller: &Caller, messages: &[Message]) -> Result<Counted, ApiError> {
        let Credential {
            api_key,
            recipients: meter,
            ..
        } = &*caller.0;
        let recipients = messages.iter().map(|message| message.recipients.len());
        let recipients: usize = recipients.sum();
        let users = match api_key.messages_per_user_per_minute {
            Some(per_minute) => self.count_users(api_key, per_minute, messages)?,
            None => CountedUses::default(),
        };
        let message = "this API key sends to too many recipients";
        match take_rate(meter.as_ref(), recipients as u32, message) {
            Ok(recipients) => Ok(Counted { users, recipients }),
            Err(refused) => {
                self.user_limits.give_back(users);
                Err(refused)
            }
        }
    }

    /// For messages that were counted, but not stored.
    pub fn give_back(&self, caller: &Caller, counted: Counted) {
        self.user_limits.give_back(counted.users);
        if let (Some(meter), Some(taken)) = (&caller.0.recipients, counted.recipients) {
            meter.give_back(taken);
        }
    }

    fn count_users(
        &self,
        api_key: &ApiKey,
        per_minute: NonZeroU32,
        messages: &[Message],
    ) -> Result<CountedUses, ApiError> {
        let mut users = Vec::with_capacity(messages.len());
        for message in messages {
            // They are sorted, so all devices of a user are together and count once.
            let recipients = message
                .recipients
                .chunk_by(|one, next| one.user == next.user);
            users.extend(recipients.map(|devices| {
                let user = &devices[0].user;
                self.user_limits.hash(Some(&api_key.id), &message.app, user)
            }));
        }
        users.sort_unstable();
        let mut of_users = users.chunk_by(UserHash::eq);
        if of_users.any(|messages| messages.len() > per_minute.get() as usize) {
            return Err(ApiError::too_many_for_a_user(per_minute));
        }
        self.user_limits
            .take(per_minute, users)
            .map_err(|OverLimit { users, retry_after }| {
                ApiError::user_rate_limited(users, retry_after)
            })
    }
}

/// Messages that were counted against the limits of an API key.
pub struct Counted {
    users: CountedUses,
    /// `None` without a limit.
    recipients: Option<Taken>,
}

/// The slot of a request that runs.
struct Entered {
    _slot: Permit,
    is_small: bool,
}

/// Who sent a request. The handlers get it as an `Extension`.
#[derive(Clone)]
pub struct Caller(Arc<Credential>);

impl Caller {
    pub fn api_key(&self) -> &ApiKey {
        &self.0.api_key
    }

    /// Checks the app first, so that nobody learns which other apps there are.
    pub fn require(&self, app: &str, permission: Permission) -> Result<(), ApiError> {
        if !self.api_key().apps.contains(app) {
            return Err(ApiError::unknown_app());
        }
        self.require_permission(permission)
    }

    /// For paths without an app.
    pub fn require_permission(&self, permission: Permission) -> Result<(), ApiError> {
        let has_it = self.api_key().permissions.contains(&permission);
        has_it
            .then_some(())
            .ok_or_else(|| ApiError::forbidden(permission.name()))
    }
}

/// Runs a request with a known API key that is within the limits.
pub async fn admit(
    State(api): State<Arc<Api>>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let Admission { refused_bodies, .. } = &api.admission;
    let credential = api.admission.authenticate(request.headers());
    if credential.is_some() {
        refused_bodies.expect(&mut request, Sender::Backend);
    }
    let entered = api.admission.enter(&mut request)?;
    let credential = credential.ok_or_else(|| {
        ApiError::unauthorized("send a known API key as Authorization: Bearer <key>")
    })?;
    let _key_slot = credential.slots.take(1, entered.is_small).ok_or_else(|| {
        let message = "this API key has too many open requests";
        ApiError::rate_limited(message, OPEN_REQUESTS_RETRY_AFTER)
    })?;
    let message = "this API key sends too many requests";
    take_rate(credential.requests.as_ref(), 1, message)?;
    let caller = Caller(Arc::clone(credential));
    request.extensions_mut().insert(caller);
    run(request, next).await
}

/// Runs a request whose handler checks a signature of its body. Until then, anybody can have sent it, so it
/// shares the slots of the apps.
pub async fn admit_signed(
    State(api): State<Arc<Api>>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let entered = api.admission.enter(&mut request)?;
    let slot = api.admission.client_slots.take(1, entered.is_small);
    let _client_slot = slot.ok_or_else(|| {
        let message = "there are too many open requests without an API key";
        ApiError::rate_limited(message, OPEN_REQUESTS_RETRY_AFTER)
    })?;
    run(request, next).await
}

/// Runs a request of an app, whose token names the app and the user. The handler gets the
/// [`Client`](super::client_tokens::Client) as an `Extension`.
pub async fn admit_client(State(api): State<Arc<Api>>, request: Request, next: Next) -> Response {
    let check = |headers: &HeaderMap| {
        let token = bearer(headers).ok_or_else(|| {
            ApiError::unauthorized("send the token of the user as Authorization: Bearer <token>")
        })?;
        let client = api.client_tokens.check(token, now());
        client.map_err(|error| ApiError::unauthorized(error.0))
    };
    admit_checked_client(&api, check, request, next).await
}

/// `check` reads the token, which tests replace.
pub async fn admit_checked_client(
    api: &Api,
    check: impl FnOnce(&HeaderMap) -> Result<Client, ApiError>,
    mut request: Request,
    next: Next,
) -> Response {
    let origin = request.headers().get(header::ORIGIN).cloned();
    // Until the token is read, any app can be meant.
    let mut app = None;
    let answer = async {
        let admission = &api.admission;
        let entered = admission.enter(&mut request)?;
        let slot = admission.client_slots.take(1, entered.is_small);
        let _client_slot = slot.ok_or_else(|| {
            let message = "the apps have too many open requests";
            ApiError::rate_limited(message, OPEN_REQUESTS_RETRY_AFTER)
        })?;
        let client = check(request.headers())?;
        admission.refused_bodies.expect(&mut request, Sender::App);
        app = Some(client.app.clone());
        let user = admission.user_limits.hash(None, &client.app, &client.user);
        let taken = admission
            .user_limits
            .take(CLIENT_REQUESTS_PER_MINUTE, vec![user]);
        taken.map_err(|OverLimit { retry_after, .. }| {
            ApiError::rate_limited("this user sends too many requests", retry_after)
        })?;
        request.extensions_mut().insert(client);
        run(request, next).await
    };
    let mut response = answer.await.into_response();
    cors::allow(api, origin.as_ref(), app.as_ref(), response.headers_mut());
    response
}

async fn run(request: Request, next: Next) -> Result<Response, ApiError> {
    timeout(REQUEST_TIMEOUT, next.run(request))
        .await
        .map_err(|_| {
            warn!("a request took too long");
            ApiError::unavailable("the request took too long")
        })
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let authorization = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, secret) = authorization.split_once(' ')?;
    scheme.eq_ignore_ascii_case("Bearer").then(|| secret.trim())
}

/// Allows the uses of a second at once.
fn per_second(limit: NonZeroU32) -> Meter {
    const SECOND: Duration = Duration::from_secs(1);
    Meter::new(limit, SECOND, SECOND)
}

/// `None` without a limit.
fn take_rate(
    meter: Option<&Meter>,
    count: u32,
    message: &'static str,
) -> Result<Option<Taken>, ApiError> {
    let now = Instant::now();
    let taken = meter.map(|meter| meter.take(count, Share::All, now));
    taken
        .transpose()
        .map_err(|allowed_at| ApiError::rate_limited(message, allowed_at - now))
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        sync::atomic::{AtomicBool, Ordering::Relaxed},
        task::{Context, Poll},
    };

    use axum::{
        body::{Body, Bytes},
        http::{StatusCode, request::Builder},
    };
    use hyper::body::{Frame, SizeHint};
    use kitchen_telemetry::testing::Logs;
    use serde_json::json;
    use tokio::{
        task::JoinHandle,
        time::{advance, pause, resume, sleep},
    };

    use super::*;
    use crate::{
        api::testing::{TestAnswer, TestApi, json_request, request, skip},
        config::Config,
        testing::APP,
    };

    const PATH: &str = "/v1/apps/shop/messages";
    const BATCH_PATH: &str = "/v1/apps/shop/messages/batch";

    /// The body of a client that never sends it.
    struct UnsentBody {
        size: Option<u64>,
        is_asked: Arc<AtomicBool>,
    }

    impl HttpBody for UnsentBody {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            self.is_asked.store(true, Relaxed);
            Poll::Pending
        }

        fn size_hint(&self) -> SizeHint {
            self.size
                .map_or_else(SizeHint::default, SizeHint::with_exact)
        }
    }

    /// A request with this body, and whether something asked for the body.
    fn unsent(builder: Builder, size: Option<u64>) -> (Request, Arc<AtomicBool>) {
        let is_asked = Arc::default();
        let body = UnsentBody {
            size,
            is_asked: Arc::clone(&is_asked),
        };
        let builder = builder.header(header::CONTENT_TYPE, "application/json");
        (builder.body(Body::new(body)).unwrap(), is_asked)
    }

    /// Begins requests that stay open.
    async fn open(api: &TestApi, count: usize, size: Option<u64>) -> Vec<JoinHandle<()>> {
        let requests = (0..count).map(|_| {
            let (request, _) = unsent(request("POST", PATH), size);
            let response = tower::ServiceExt::oneshot(api.router.clone(), request);
            tokio::spawn(async move {
                response.await.unwrap();
            })
        });
        let requests = requests.collect();
        tokio::task::yield_now().await;
        requests
    }

    fn message(user: &str) -> serde_json::Value {
        json!({ "to": { "user": user }, "title": "Hello" })
    }

    async fn send(api: &TestApi) -> TestAnswer {
        api.send_json("POST", PATH, message("ann")).await
    }

    /// Without the time that the database took meanwhile, `Retry-After` has this many seconds.
    fn assert_limited(answer: &TestAnswer, code: &str, retry_after: u64) {
        assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(answer.code(), code);
        let seconds = answer.headers[header::RETRY_AFTER].to_str().unwrap();
        let seconds: u64 = seconds.parse().unwrap();
        assert!((1..=retry_after).contains(&seconds) && seconds + 10 > retry_after);
    }

    fn only_reads(config: &mut Config) {
        config.api_keys[0].apps = [APP.into()].into();
        config.api_keys[0].permissions = [Permission::MessagesRead].into();
    }

    #[tokio::test]
    async fn nothing_is_read_from_an_unknown_client() {
        let api = TestApi::new().await;
        pause();
        let wrong_key = || Request::post(PATH).header(header::AUTHORIZATION, "Bearer wrong");
        let too_large = MAX_BODY_BYTES as u64 + 1;
        for (builder, size, status) in [
            (Request::post(PATH), 100, StatusCode::UNAUTHORIZED),
            (wrong_key(), 100, StatusCode::UNAUTHORIZED),
            (wrong_key(), too_large, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let (request, is_asked) = unsent(builder, Some(size));
            assert_eq!(api.send(request).await.status, status);
            assert_eq!(Arc::strong_count(&is_asked), 1, "it is not dropped");
            sleep(Duration::from_secs(1)).await;
            assert!(!is_asked.load(Relaxed), "{status}");
        }
    }

    #[tokio::test]
    async fn a_refusal_does_not_wait_for_the_body_that_is_then_thrown_away() {
        const DEVICE: &str = "/v1/apps/shop/users/ann/devices/phone";
        let limited = TestApi::with(|config| {
            only_reads(config);
            config.api_keys[0].requests_per_second = NonZeroU32::new(4);
        })
        .await;
        let no_slot = TestApi::with(|config| config.max_concurrent_requests = 1).await;
        let all = TestApi::new().await;
        pause();
        let open = open(&no_slot, 1, Some(100)).await;
        let too_large = MAX_BODY_BYTES as u64 + 1;
        let other_app = "/v1/apps/bare/messages";
        for (api, method, path, size, status) in [
            (&limited, "POST", PATH, 100, StatusCode::FORBIDDEN),
            (&limited, "POST", PATH, too_large - 1, StatusCode::FORBIDDEN),
            (&limited, "POST", other_app, 100, StatusCode::NOT_FOUND),
            (&limited, "POST", PATH, 100, StatusCode::FORBIDDEN),
            (&limited, "POST", PATH, 100, StatusCode::TOO_MANY_REQUESTS),
            (&no_slot, "POST", PATH, 100, StatusCode::SERVICE_UNAVAILABLE),
            (&all, "POST", PATH, too_large, StatusCode::PAYLOAD_TOO_LARGE),
            (&all, "PUT", DEVICE, 1 << 20, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let (request, is_asked) = unsent(request(method, path), Some(size));
            assert_eq!(api.send(request).await.status, status);
            assert!(!is_asked.load(Relaxed), "{status} waited for the body");
            tokio::task::yield_now().await;
            assert!(is_asked.load(Relaxed), "{status}");
            assert_eq!(Arc::strong_count(&is_asked), 2);
        }
        drop(open);
    }

    #[tokio::test]
    async fn bodies_that_are_thrown_away_use_only_places_of_their_own() {
        let api = TestApi::with(|config| {
            only_reads(config);
            config.max_concurrent_requests = 1;
        })
        .await;
        pause();
        // With their slots or their memory, the first ones would keep the others out.
        let mut bodies = Vec::new();
        for _ in 0..70 {
            let (request, body) = unsent(request("POST", PATH), Some(MAX_BODY_BYTES as u64));
            assert_eq!(api.send(request).await.status, StatusCode::FORBIDDEN);
            bodies.push(body);
        }
        tokio::task::yield_now().await;
        let open = || bodies.iter().filter(|body| Arc::strong_count(body) == 2);
        assert_eq!(open().count(), 64);
        // The clients send nothing, and nobody waits for that.
        sleep(Duration::from_secs(4)).await;
        assert_eq!(open().count(), 64);
        sleep(Duration::from_secs(2)).await;
        assert_eq!(open().count(), 0);
    }

    #[tokio::test]
    async fn an_app_leaves_places_for_bodies_to_the_backends() {
        let client = Client {
            app: APP.into(),
            user: "ann".into(),
            device: None,
            can_register: true,
            scopes: [super::super::client_tokens::ClientScope::Devices].into(),
        };
        let api = TestApi::for_client(client).await;
        pause();
        let mut bodies = Vec::new();
        for _ in 0..60 {
            let (request, body) = unsent(Request::post("/v1/client/devices"), Some(1 << 20));
            assert_eq!(
                api.send(request).await.status,
                StatusCode::PAYLOAD_TOO_LARGE
            );
            bodies.push(body);
        }
        let open = bodies.iter().filter(|body| Arc::strong_count(body) == 2);
        assert_eq!(open.count(), 48);
    }

    #[tokio::test]
    async fn asks_for_a_known_key() {
        let api = TestApi::new().await;
        let secret = crate::config::testing::SECRET;
        for (value, status) in [
            (format!("Bearer {secret}"), StatusCode::OK),
            (format!("bearer  {secret}"), StatusCode::OK),
            (format!("Basic {secret}"), StatusCode::UNAUTHORIZED),
            (secret.to_owned(), StatusCode::UNAUTHORIZED),
            ("Bearer ".to_owned(), StatusCode::UNAUTHORIZED),
            ("Bearer hunter2".to_owned(), StatusCode::UNAUTHORIZED),
        ] {
            let request = Request::get(PATH).header(header::AUTHORIZATION, value);
            let answer = api.send(request.body(Body::empty()).unwrap()).await;
            assert_eq!(answer.status, status);
            let asks = answer.headers.contains_key(header::WWW_AUTHENTICATE);
            assert_eq!(asks, status == StatusCode::UNAUTHORIZED);
            assert!(!answer.body.to_string().contains("hunter2"));
        }
    }

    #[tokio::test]
    async fn large_requests_leave_slots_for_small_ones() {
        let limit = |config: &mut Config| {
            config.max_concurrent_requests = 8;
            // Another key, because each can take only half of the slots.
            let mut other = config.api_keys[0].clone();
            other.secret_sha256 = crate::config::testing::hash("other");
            config.api_keys.push(other);
        };
        let api = TestApi::with(limit).await;
        // The key has 4 slots, of which 3 are for all requests.
        let mut requests = open(&api, 5, None).await;
        assert!(requests[3].is_finished() && requests[4].is_finished());
        assert!(requests[..3].iter().all(|request| !request.is_finished()));
        let answer = send(&api).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        requests.extend(open(&api, 1, Some(100)).await);
        assert_limited(&send(&api).await, "rate_limited", 1);

        // The others have the rest of the slots of the node.
        let other = Request::get(PATH).header(header::AUTHORIZATION, "Bearer other");
        let answer = api.send(other.body(Body::empty()).unwrap()).await;
        assert_eq!(answer.status, StatusCode::OK);
        for request in requests {
            request.abort();
            let _ = request.await;
        }
        assert_eq!(send(&api).await.status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn a_node_without_a_free_slot_is_unavailable() {
        let api = TestApi::with(|config| config.max_concurrent_requests = 1).await;
        let _requests = open(&api, 1, Some(100)).await;
        let answer = send(&api).await;
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(answer.code(), "unavailable");
        assert_eq!(answer.headers[header::RETRY_AFTER], "1");
        // Probes need no slot.
        let answer = api.without_key("GET", "/health/ready").await;
        assert_eq!(answer.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn large_bodies_leave_memory_for_small_ones() {
        let api = TestApi::new().await;
        let _requests = open(&api, 3, Some(MAX_BODY_BYTES as u64)).await;
        let (large, is_asked) = unsent(request("POST", PATH), Some(100_000));
        let answer = api.send(large).await;
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            answer.message(),
            "the node has no memory left for the request"
        );
        assert!(!is_asked.load(Relaxed));
        assert_eq!(send(&api).await.status, StatusCode::ACCEPTED);

        // Its size is not known before, so it is refused as soon as it needs memory.
        let body = Body::from(message("ann").to_string());
        let mut unknown = json_request("POST", PATH, "");
        *unknown.body_mut() = Body::from_stream(body.into_data_stream());
        assert_eq!(
            api.send(unknown).await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_client_that_is_too_slow_loses_its_slot() {
        let api = TestApi::with(|config| config.max_concurrent_requests = 1).await;
        let (logs, _guards) = Logs::collect();
        pause();
        let (request, _) = unsent(request("POST", PATH), Some(100));
        let start = Instant::now();
        let answer = api.send(request).await;
        assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(start.elapsed().as_secs(), REQUEST_TIMEOUT.as_secs());
        resume();
        assert_eq!(send(&api).await.status, StatusCode::ACCEPTED);
        assert_eq!(logs.lines().len(), 1);
    }

    /// A request that is wrong, so that it needs no database.
    async fn ask_wrongly(api: &TestApi) -> TestAnswer {
        api.call("GET", &format!("{PATH}?limit=0")).await
    }

    #[tokio::test]
    async fn a_key_has_a_rate_of_requests() {
        let api = limited(REQUESTS, 2).await;
        pause();
        for _ in 0..2 {
            assert_eq!(ask_wrongly(&api).await.code(), "invalid_request");
        }
        let (request, is_asked) = unsent(request("POST", PATH), Some(100));
        assert_limited(&api.send(request).await, "rate_limited", 1);
        assert!(!is_asked.load(Relaxed));
        advance(Duration::from_millis(500)).await;
        assert_eq!(ask_wrongly(&api).await.code(), "invalid_request");
        assert_limited(&ask_wrongly(&api).await, "rate_limited", 1);
    }

    #[tokio::test]
    async fn a_key_has_a_rate_of_recipients() {
        let api = limited(RECIPIENTS, 1).await;
        let batch = json!({ "messages": vec![message("ann"); 60] });
        let answer = api.send_json("POST", BATCH_PATH, &batch).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        let answer = api.send_json("POST", BATCH_PATH, &batch).await;
        assert_limited(&answer, "rate_limited", 60);
        assert_eq!(api.messages().await.len(), 60);
        // A preview sends nothing, so it counts nothing.
        let preview = "/v1/apps/shop/messages/preview";
        let answer = api.send_json("POST", preview, message("ann")).await;
        assert_eq!(answer.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn counts_the_messages_of_each_user() {
        let api = limited(USER_MESSAGES, 2).await;
        let to = |to| json!({ "to": to, "title": "Hello" });
        let devices = json!([
            { "user": "ann", "device": "phone" },
            { "user": "ann", "device": "tablet" },
        ]);
        // Two devices are one user, and one message for her.
        let messages = [to(json!({ "devices": devices })), message("ann")];
        let answer = api.send_json("POST", BATCH_PATH, json!({ "messages": messages }));
        assert_eq!(answer.await.status, StatusCode::ACCEPTED);
        let answer = api.send_json("POST", PATH, to(json!({ "users": ["ann", "bob"] })));
        let answer = answer.await;
        assert_limited(&answer, "user_rate_limited", 30);
        let message = "too many messages for 1 of the users in this request";
        assert_eq!(answer.message(), message);
        // Bob got nothing, so nothing was counted.
        let messages = vec![to(json!({ "user": "bob" })); 2];
        let answer = api.send_json("POST", BATCH_PATH, json!({ "messages": messages }));
        assert_eq!(answer.await.status, StatusCode::ACCEPTED);
    }

    /// No wait helps when a user would get more at once than a minute allows.
    #[tokio::test]
    async fn a_request_that_a_limit_never_allows_is_wrong() {
        let api = limited(USER_MESSAGES, 2).await;
        let send = async |count| {
            let batch = json!({ "messages": vec![message("ann"); count] });
            api.send_json("POST", BATCH_PATH, batch).await
        };
        let answer = send(3).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(answer.code(), "invalid_request");
        assert_eq!(answer.headers.get(header::RETRY_AFTER), None);
        let message = answer.message();
        assert!(
            message.contains("messages_per_user_per_minute"),
            "{message}"
        );
        assert_eq!(send(2).await.status, StatusCode::ACCEPTED);
        assert_eq!(send(3).await.code(), "invalid_request");
        assert_eq!(send(1).await.code(), "user_rate_limited");
    }

    type SetLimit = fn(&mut ApiKey, Option<NonZeroU32>);

    const REQUESTS: SetLimit = |key, limit| key.requests_per_second = limit;
    const RECIPIENTS: SetLimit = |key, limit| key.recipients_per_second = limit;
    const USER_MESSAGES: SetLimit = |key, limit| key.messages_per_user_per_minute = limit;

    /// Both limits of messages, with the code of the answer that they give.
    const LIMITS: [(SetLimit, &str); 2] = [
        (RECIPIENTS, "rate_limited"),
        (USER_MESSAGES, "user_rate_limited"),
    ];

    /// An API with this limit for its key.
    async fn limited(set: SetLimit, limit: u32) -> TestApi {
        TestApi::with(|config| set(&mut config.api_keys[0], NonZeroU32::new(limit))).await
    }

    /// Sends a message to 30 users. With a limit of 1, no other one is allowed for half a minute, however
    /// slow the database is.
    async fn send_to_many(api: &TestApi, first: &str, key: Option<&'static str>) -> TestAnswer {
        let others = (1..30).map(|number| number.to_string());
        let users: Vec<_> = std::iter::once(first.to_owned()).chain(others).collect();
        let message = json!({ "to": { "users": users }, "title": "Hello" });
        let mut request = json_request("POST", PATH, message);
        if let Some(key) = key {
            let headers = request.headers_mut();
            headers.insert("idempotency-key", header::HeaderValue::from_static(key));
        }
        api.send(request).await
    }

    /// The caller did not get the first answer. It must learn that the users have the message, and not
    /// that nothing was accepted.
    #[tokio::test]
    async fn a_repeated_request_gets_its_answer_at_a_limit() {
        for (limit, code) in LIMITS {
            let api = limited(limit, 1).await;
            let key = Some("order-7");
            let sent = send_to_many(&api, "ann", key).await;
            assert_eq!(sent.status, StatusCode::ACCEPTED);
            let repeated = send_to_many(&api, "ann", key).await;
            assert_eq!(
                (repeated.status, repeated.body),
                (StatusCode::OK, sent.body)
            );
            let other = send_to_many(&api, "bob", key).await;
            assert_eq!(other.code(), "idempotency_conflict");
            for key in [None, Some("order-8")] {
                assert_eq!(send_to_many(&api, "ann", key).await.code(), code);
            }
            assert_eq!(api.messages().await.len(), 1);
            api.node.store.close().await;
            assert_eq!(send_to_many(&api, "ann", key).await.code(), code);
        }
    }

    #[tokio::test]
    async fn a_key_with_too_many_requests_does_not_make_the_database_work() {
        let api = TestApi::new().await;
        let key = Some("order-7");
        let sent = send_to_many(&api, "ann", key).await;
        assert_eq!(sent.status, StatusCode::ACCEPTED);
        let limit = |config: &mut Config| REQUESTS(&mut config.api_keys[0], NonZeroU32::new(1));
        let api = api.restarted(limit).await;
        pause();
        assert_eq!(ask_wrongly(&api).await.code(), "invalid_request");
        // The database would know the key.
        assert_limited(&send_to_many(&api, "ann", key).await, "rate_limited", 1);
    }

    /// While the database is away, a backend tries again. After that, the message must get through.
    #[tokio::test]
    async fn messages_that_were_not_stored_do_not_count() {
        for (limit, code) in LIMITS {
            let api = TestApi::new().await;
            let key = Some("order-7");
            let sent = send_to_many(&api, "ann", key).await;
            assert_eq!(sent.status, StatusCode::ACCEPTED);
            let limit = |config: &mut Config| limit(&mut config.api_keys[0], NonZeroU32::new(1));
            let api = api.restarted(limit).await;
            api.node.store.refuse_next_write().await;
            for (user, key, status) in [
                ("ann", None, StatusCode::SERVICE_UNAVAILABLE),
                ("ann", key, StatusCode::OK),
                ("bob", key, StatusCode::CONFLICT),
                ("ann", None, StatusCode::ACCEPTED),
            ] {
                assert_eq!(send_to_many(&api, user, key).await.status, status);
            }
            assert_eq!(send_to_many(&api, "ann", None).await.code(), code);
        }
    }

    #[tokio::test]
    async fn messages_that_may_be_stored_count() {
        for (limit, code) in LIMITS {
            let api = limited(limit, 1).await;
            api.node.store.lose_answer();
            let answer = send_to_many(&api, "ann", None).await;
            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(send_to_many(&api, "ann", None).await.code(), code);
        }
    }

    #[tokio::test]
    async fn a_request_that_one_limit_refuses_does_not_count_for_the_other() {
        let api = TestApi::with(|config| {
            for (limit, _) in LIMITS {
                limit(&mut config.api_keys[0], NonZeroU32::new(1));
            }
        })
        .await;
        let sent = send_to_many(&api, "ann", None).await;
        assert_eq!(sent.status, StatusCode::ACCEPTED);
        let send_to = async |user| api.send_json("POST", PATH, message(user)).await;
        assert_eq!(send_to("ann").await.code(), "user_rate_limited");
        assert_eq!(send_to("bob").await.code(), "rate_limited");
        // Exactly the time of the recipients that were stored.
        skip(Duration::from_secs(30)).await;
        assert_eq!(send_to("bob").await.status, StatusCode::ACCEPTED);
    }
}
