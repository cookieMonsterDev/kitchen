//! The tokens that prove to a provider who we are. They are renewed before they end, so that no
//! request waits for one.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt::{self, Debug, Formatter},
    mem,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use futures_util::{StreamExt, stream::FuturesUnordered};
use http::{HeaderValue, StatusCode, header::CONTENT_TYPE};
use kitchen_config::Secret;
use kitchen_http::describe;
use opentelemetry::trace::{SpanKind, Status, TraceContextExt};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Url;
use serde::{Deserialize, Deserializer};
use serde_json::json;
use tokio::{
    select,
    sync::{mpsc, watch},
    task::spawn_blocking,
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{Backoff, TargetKey, apns, documented, read_start, retry_after, words_of};
use crate::{
    config::{ApnsKey, Apps, FcmConfig, HarmonyosConfig, WebPushConfig},
    locks,
    message::Environment,
    model::{Millis, ProviderKind, millis, now},
    outage::OutageLog,
    reason::Reason,
    shutdown::Shutdown,
    telemetry::Metrics,
    transport::Answer,
};

const MINUTE: Millis = 60_000;
const HOUR: Millis = 60 * MINUTE;

/// Google asks for at least 10 seconds.
const GOOGLE_TIMEOUT: Duration = Duration::from_secs(10);

/// No more of an answer is read. Its token has
/// [at most 2,048 bytes](https://developers.google.com/identity/protocols/oauth2#size).
const MAX_GOOGLE_ANSWER_BYTES: usize = 64 * 1024;

/// The longest wait after a failure, unless Google asks for a longer one.
const MAX_RETRY_INTERVAL: Duration = Duration::from_mins(1);

/// The words that Google documents for a refused login, in
/// <https://developers.google.com/identity/protocols/oauth2/service-account#error-codes>.
const GOOGLE_ERRORS: &[&str] = &[
    "access_denied",
    "admin_policy_enforced",
    "deleted_client",
    "disabled_client",
    "invalid_client",
    "invalid_grant",
    "invalid_scope",
    "org_internal",
    "unauthorized_client",
];

/// Documented Microsoft Entra ID AADSTS error prefixes for wrong WNS credentials.
const ENTRA_ERRORS: &[&str] = &[
    "AADSTS7000215",
    "AADSTS7000222",
    "AADSTS700016",
    "AADSTS90002",
];

/// Normalizes a target key to the token sharing scope. WNS tokens are scoped to one app across all
/// `*.notify.windows.com` channel hosts.
fn access_key(target: &TargetKey) -> TargetKey {
    if target.provider == ProviderKind::Wns && !target.scope.is_empty() {
        return TargetKey {
            app: target.app.clone(),
            provider: target.provider,
            scope: "".into(),
        };
    }
    target.clone()
}
/// The value of `authorization`, ready to be used by many requests.
#[derive(Clone)]
pub struct Access {
    pub authorization: HeaderValue,
    /// One for each VAPID key of the app, with the public key. A subscription knows only one of them.
    pub of_vapid_keys: Vec<([u8; 65], HeaderValue)>,
    pub valid_until: Millis,
}

impl Debug for Access {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("Access(hidden)")
    }
}

#[derive(Clone, Debug)]
pub enum AccessState {
    /// The first one is on its way.
    Pending,
    Ready(Arc<Access>),
    /// There is no valid one, because the provider refused the credentials or cannot be reached. It is
    /// tried again. The target is paused with this reason until then.
    Failed(Reason),
}

/// The access of every target that is in use.
pub struct AccessTokens {
    source: Source,
}

enum Source {
    Providers(Renewal),
    #[cfg(test)]
    AlwaysReady(watch::Sender<AccessState>),
}

impl AccessTokens {
    pub(super) fn new(apps: &Apps, http: reqwest::Client, metrics: Metrics) -> Self {
        Self {
            source: Source::Providers(Renewal {
                metrics,
                ..Renewal::new(apps, Google::Http(http), now)
            }),
        }
    }

    #[cfg(test)]
    pub fn always_ready() -> Self {
        let access = AccessState::Ready(Arc::new(super::testing::access()));
        Self {
            source: Source::AlwaysReady(watch::Sender::new(access)),
        }
    }

    /// Changes the access of all targets, which was always ready until then.
    #[cfg(test)]
    pub fn change(&self, access: AccessState) {
        let Source::AlwaysReady(state) = &self.source else {
            panic!("only for tests");
        };
        state.send_replace(access);
    }

    /// The access of a target, now and after each change. The first call for a target begins to renew
    /// it.
    pub fn watch(&self, target: &TargetKey) -> watch::Receiver<AccessState> {
        match &self.source {
            Source::Providers(renewal) => renewal.watch(target),
            #[cfg(test)]
            Source::AlwaysReady(state) => state.subscribe(),
        }
    }

    /// Asks for a new one, because the provider refused the one of a request that went out at `sent_at`.
    /// It does nothing when there is a new one since then, or when its age cannot be the reason.
    pub fn refresh(&self, target: &TargetKey, sent_at: Millis) {
        match &self.source {
            Source::Providers(renewal) => renewal.refresh(target, sent_at),
            #[cfg(test)]
            Source::AlwaysReady(_) => {}
        }
    }

    /// Forgets a target that has no connection any more.
    pub fn forget(&self, target: &TargetKey) {
        match &self.source {
            Source::Providers(renewal) => renewal.forget(target),
            #[cfg(test)]
            Source::AlwaysReady(_) => {}
        }
    }

    pub(super) async fn renew(&self, shutdown: &Shutdown) {
        match &self.source {
            Source::Providers(renewal) => renewal.run(shutdown).await,
            #[cfg(test)]
            Source::AlwaysReady(_) => shutdown.stop.cancelled().await,
        }
    }
}

struct Renewal {
    apps: Apps,
    google: Google,
    metrics: Metrics,
    clock: Box<dyn Fn() -> Millis + Send + Sync>,
    entries: Mutex<HashMap<TargetKey, TrackedEntry>>,
    added: mpsc::UnboundedSender<Arc<Entry>>,
    /// Those that [`Self::run`] has to take. Only it locks this.
    to_take: tokio::sync::Mutex<mpsc::UnboundedReceiver<Arc<Entry>>>,
}

struct TrackedEntry {
    entry: Arc<Entry>,
    /// Open target scopes sharing this entry (e.g. multiple WNS channel origins for one app).
    scopes: HashSet<Arc<str>>,
}

struct Entry {
    target: TargetKey,
    state: watch::Sender<AccessState>,
    /// When the last request went out whose token the provider refused.
    refused: watch::Sender<Millis>,
    forgotten: CancellationToken,
}

/// What a token is made from.
enum Credentials<'a> {
    Apple {
        team_id: &'a str,
        key: &'a ApnsKey,
    },
    Google {
        config: &'a FcmConfig,
        outages: OutageLog,
    },
    /// The keys of the app, with which each push service gets tokens of its own.
    Vapid {
        config: &'a WebPushConfig,
        origin: &'a str,
    },
    /// OAuth 2.0 client credentials flow (HMS, WNS).
    OAuthClient {
        token_url: &'a Url,
        client_id: &'a str,
        client_secret: &'a Secret,
        scope: Option<&'a str>,
        outages: OutageLog,
    },
    /// Self-signed PS256 JWT (HarmonyOS 5+ Push Kit v3).
    Harmonyos {
        config: &'a HarmonyosConfig,
    },
    /// Providers that need no provider-level access token (Ubuntu Touch, Direct Socket).
    None,
}

struct Token {
    access: Access,
    issued_at: Millis,
    renew_at: Millis,
    /// It is renewed when the provider refuses it in a request that went out after this.
    refresh_from: Millis,
}

impl Renewal {
    fn new(
        apps: &Apps,
        google: Google,
        clock: impl Fn() -> Millis + Send + Sync + 'static,
    ) -> Self {
        let (added, to_take) = mpsc::unbounded_channel();
        Self {
            apps: apps.clone(),
            google,
            metrics: Metrics::default(),
            clock: Box::new(clock),
            entries: Mutex::default(),
            added,
            to_take: to_take.into(),
        }
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<TargetKey, TrackedEntry>> {
        locks::lock(&self.entries)
    }

    fn watch(&self, target: &TargetKey) -> watch::Receiver<AccessState> {
        let key = access_key(target);
        let mut entries = self.entries();
        let tracked = entries.entry(key.clone()).or_insert_with(|| {
            let entry = Arc::new(Entry {
                target: key,
                state: watch::Sender::new(AccessState::Pending),
                refused: watch::Sender::new(0),
                forgotten: CancellationToken::new(),
            });
            self.added
                .send(entry.clone())
                .expect("the receiver is ours");
            TrackedEntry {
                entry,
                scopes: HashSet::new(),
            }
        });
        tracked.scopes.insert(target.scope.clone());
        tracked.entry.state.subscribe()
    }

    fn refresh(&self, target: &TargetKey, sent_at: Millis) {
        let key = access_key(target);
        if let Some(tracked) = self.entries().get(&key) {
            tracked.entry.refused.send_replace(sent_at);
        }
    }

    fn forget(&self, target: &TargetKey) {
        let key = access_key(target);
        let mut entries = self.entries();
        let Some(tracked) = entries.get_mut(&key) else {
            return;
        };
        tracked.scopes.remove(&target.scope);
        if tracked.scopes.is_empty()
            && let Some(removed) = entries.remove(&key)
        {
            removed.entry.forgotten.cancel();
        }
    }

    /// Renews each token on its own, so that a slow login does not delay the others.
    async fn run(&self, shutdown: &Shutdown) {
        let mut to_take = self.to_take.lock().await;
        let mut renewals = FuturesUnordered::new();
        loop {
            select! {
                () = shutdown.stop.cancelled() => return,
                Some(entry) = to_take.recv() => renewals.push(async move {
                    let renewal = self.keep_valid(&entry);
                    entry.forgotten.run_until_cancelled(renewal).await;
                }),
                Some(()) = renewals.next() => {}
            }
        }
    }

    async fn keep_valid(&self, entry: &Entry) {
        let Some(credentials) = self.credentials(&entry.target) else {
            entry.fail(Reason::ProviderNotConfigured);
            return;
        };
        let mut refused = entry.refused.subscribe();
        let mut is_refused = false;
        loop {
            let token = match &credentials {
                Credentials::Apple { team_id, key } => {
                    apple_token(team_id, key, (self.clock)(), is_refused)
                }
                Credentials::Google { config, outages } => {
                    self.google_token(entry, config, outages, is_refused).await
                }
                Credentials::Vapid { config, origin } => {
                    vapid_token(config, origin, (self.clock)())
                }
                Credentials::OAuthClient {
                    token_url,
                    client_id,
                    client_secret,
                    scope,
                    outages,
                } => {
                    self.oauth_client_token(
                        entry,
                        token_url,
                        client_id,
                        client_secret,
                        *scope,
                        outages,
                        is_refused,
                    )
                    .await
                }
                Credentials::Harmonyos { config } => {
                    let mut token = harmonyos_token(config, (self.clock)()).await;
                    // Requests sent before signing completed used the previous JWT.
                    token.refresh_from = (self.clock)();
                    token
                }
                Credentials::None => {
                    let access = Arc::new(Access {
                        authorization: HeaderValue::from_static(""),
                        of_vapid_keys: Vec::new(),
                        valid_until: Millis::MAX,
                    });
                    entry.state.send_replace(AccessState::Ready(access));
                    return;
                }
            };
            let access = Arc::new(token.access.clone());
            entry.state.send_replace(AccessState::Ready(access));
            is_refused = self.wait_until_due(entry, &token, &mut refused).await;
        }
    }

    fn credentials<'a>(&'a self, target: &'a TargetKey) -> Option<Credentials<'a>> {
        let app = self.apps.get(&target.app)?;
        Some(match target.provider {
            ProviderKind::Apns => {
                let config = app.apns.as_ref()?;
                let environment = if *target.scope == *apns::SANDBOX {
                    Environment::Sandbox
                } else {
                    Environment::Production
                };
                Credentials::Apple {
                    team_id: &config.team_id,
                    key: config.key_for(environment),
                }
            }
            ProviderKind::Fcm => Credentials::Google {
                config: app.fcm.as_ref()?,
                outages: OutageLog::new(format!("the login at Google of the app {}", app.name)),
            },
            ProviderKind::WebPush => Credentials::Vapid {
                config: app.web_push.as_ref()?,
                origin: &target.scope,
            },
            ProviderKind::Hms => {
                let config = app.hms.as_ref()?;
                Credentials::OAuthClient {
                    token_url: &config.token_url,
                    client_id: &config.client_id,
                    client_secret: &config.client_secret,
                    scope: None,
                    outages: OutageLog::new(format!(
                        "the login at Huawei HMS of the app {}",
                        app.name
                    )),
                }
            }
            ProviderKind::Harmonyos => Credentials::Harmonyos {
                config: app.harmonyos.as_ref()?,
            },
            ProviderKind::Wns => {
                let config = app.wns.as_ref()?;
                Credentials::OAuthClient {
                    token_url: &config.token_url,
                    client_id: &config.client_id,
                    client_secret: &config.client_secret,
                    scope: Some("https://wns.windows.com/.default"),
                    outages: OutageLog::new(format!(
                        "the login at Microsoft Entra of the app {}",
                        app.name
                    )),
                }
            }
            ProviderKind::UbuntuTouch => {
                app.ubuntu_touch.as_ref()?;
                Credentials::None
            }
            ProviderKind::Socket => {
                app.direct.as_ref()?;
                Credentials::None
            }
        })
    }

    /// Returns when a token has to be replaced, and whether that is because the provider refused it.
    async fn wait_until_due(
        &self,
        entry: &Entry,
        token: &Token,
        refused: &mut watch::Receiver<Millis>,
    ) -> bool {
        loop {
            select! {
                () = self.sleep(token.issued_at, token.renew_at) => return false,
                Ok(()) = refused.changed() => {
                    let sent_at = *refused.borrow_and_update();
                    if sent_at >= token.refresh_from {
                        return true;
                    }
                    if entry.target.provider == ProviderKind::Apns && sent_at >= token.issued_at {
                        let app = &entry.target.app;
                        warn!(%app, "Apple says that a new token is too old. Check the clock of this server");
                    }
                }
            }
        }
    }

    /// Asks until Google gives a token. The current one is used as long as it is valid, unless it was
    /// refused.
    async fn google_token(
        &self,
        entry: &Entry,
        config: &FcmConfig,
        outages: &OutageLog,
        is_refused: bool,
    ) -> Token {
        let mut failures = 0;
        loop {
            let failure = match self.ask_google(config).await {
                Ok(token) => {
                    outages.record_success();
                    return token;
                }
                Err(failure) => failure,
            };
            outages.record_failure(&failure.text);
            failures += 1;
            let wait = Backoff::doubling(Duration::from_secs(1)).after(failures);
            let wait = wait.min(MAX_RETRY_INTERVAL).max(failure.retry_after);
            let failed_at = (self.clock)();
            let retry_at = failed_at.saturating_add(millis(wait));
            let valid_until = if is_refused { 0 } else { entry.valid_until() };
            self.sleep(failed_at, retry_at.min(valid_until)).await;
            if valid_until <= retry_at {
                entry.fail(failure.reason);
                self.sleep(failed_at, retry_at).await;
            }
        }
    }

    /// Asks an OAuth 2.0 client credentials token endpoint (HMS, WNS) until it grants a token.
    #[allow(clippy::too_many_arguments)]
    async fn oauth_client_token(
        &self,
        entry: &Entry,
        token_url: &Url,
        client_id: &str,
        client_secret: &Secret,
        scope: Option<&str>,
        outages: &OutageLog,
        is_refused: bool,
    ) -> Token {
        let mut failures = 0;
        loop {
            let failure = match self
                .ask_oauth_client(token_url, client_id, client_secret, scope)
                .await
            {
                Ok(token) => {
                    outages.record_success();
                    return token;
                }
                Err(failure) => failure,
            };
            outages.record_failure(&failure.text);
            failures += 1;
            let wait = Backoff::doubling(Duration::from_secs(1)).after(failures);
            let wait = wait.min(MAX_RETRY_INTERVAL).max(failure.retry_after);
            let failed_at = (self.clock)();
            let retry_at = failed_at.saturating_add(millis(wait));
            let valid_until = if is_refused { 0 } else { entry.valid_until() };
            self.sleep(failed_at, retry_at.min(valid_until)).await;
            if valid_until <= retry_at {
                entry.fail(failure.reason);
                self.sleep(failed_at, retry_at).await;
            }
        }
    }

    async fn ask_oauth_client(
        &self,
        token_url: &Url,
        client_id: &str,
        client_secret: &Secret,
        scope: Option<&str>,
    ) -> Result<Token, Failure> {
        let issued_at = (self.clock)();
        let mut form = format!(
            "grant_type=client_credentials&client_id={}&client_secret={}",
            form_encode(client_id),
            form_encode(client_secret.expose())
        );
        if let Some(scope) = scope {
            form.push_str("&scope=");
            form.push_str(&form_encode(scope));
        }
        self.exchange_oauth(token_url, form, issued_at).await
    }

    /// <https://developers.google.com/identity/protocols/oauth2/service-account#authorizingrequests>
    async fn ask_google(&self, config: &FcmConfig) -> Result<Token, Failure> {
        let issued_at = (self.clock)();
        let claims = json!({
            "iss": config.client_email,
            "scope": "https://www.googleapis.com/auth/firebase.messaging",
            "aud": "https://oauth2.googleapis.com/token",
            "iat": issued_at / 1000,
            "exp": issued_at / 1000 + 3600,
        });
        let (key, key_id) = (config.key.clone(), config.key_id.clone());
        let assertion = spawn_blocking(move || key.sign(key_id.as_deref(), &claims));
        let assertion = assertion.await.expect("signing does not panic");
        let grant = "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer";
        let form = format!("grant_type={grant}&assertion={assertion}");
        self.exchange_oauth(&config.token_url, form, issued_at)
            .await
    }

    async fn exchange_oauth(
        &self,
        token_url: &Url,
        form: String,
        issued_at: Millis,
    ) -> Result<Token, Failure> {
        #[derive(Deserialize)]
        struct Granted {
            access_token: Box<str>,
            #[serde(deserialize_with = "deserialize_expires_in")]
            expires_in: u32,
        }

        let span = self.metrics.span("login", SpanKind::Client);
        let answer = self.google.ask(token_url, form).await;
        let answer = answer.and_then(|answer| match answer.status.is_success() {
            true => Ok(answer),
            false => Err(Failure::refused(&answer, issued_at)),
        });
        let answer = answer.inspect_err(|failure| {
            span.span().set_status(Status::error(failure.text.clone()));
        })?;
        let granted = serde_json::from_slice(&answer.body)
            .ok()
            .and_then(|granted: Granted| {
                let authorization = secret(&format!("Bearer {}", granted.access_token))?;
                Some((authorization, Millis::from(granted.expires_in) * 1000))
            });
        let (authorization, life) = match granted {
            Some(granted) => granted,
            None => {
                // Huawei OAuth does not document which HTTP status comes with its JSON error body,
                // so a 200 without `access_token` can still carry a documented error/sub_error.
                let failure = Failure::from_hms_error(&answer, issued_at).unwrap_or(Failure {
                    reason: Reason::ProviderUnavailable,
                    text: "an answer without a token".into(),
                    retry_after: Duration::ZERO,
                });
                span.span().set_status(Status::error(failure.text.clone()));
                return Err(failure);
            }
        };
        Ok(Token {
            access: Access {
                authorization,
                of_vapid_keys: Vec::new(),
                valid_until: issued_at + life,
            },
            issued_at,
            renew_at: issued_at + (life - 5 * MINUTE).max(life / 2).max(MINUTE),
            // Requests that went out during the login had the token before this one.
            refresh_from: (self.clock)(),
        })
    }

    /// Waits for a time of the wall clock. A machine that was suspended and a clock that was changed
    /// are noticed within a minute. When the clock was set back to before `start`, `end` has no meaning
    /// any more, and the wait is over.
    async fn sleep(&self, start: Millis, end: Millis) {
        loop {
            let now = (self.clock)();
            if now >= end || now < start - MINUTE {
                return;
            }
            sleep(Duration::from_millis(
                (end - now).min(MINUTE).unsigned_abs(),
            ))
            .await;
        }
    }
}

impl Entry {
    fn valid_until(&self) -> Millis {
        match &*self.state.borrow() {
            AccessState::Ready(access) => access.valid_until,
            AccessState::Pending | AccessState::Failed(_) => 0,
        }
    }

    fn fail(&self, reason: Reason) {
        self.state.send_if_modified(|state| {
            let is_new = !matches!(state, AccessState::Failed(current) if *current == reason);
            *state = AccessState::Failed(reason);
            is_new
        });
    }
}

/// Why Google gave no token. The text is for the log, and has only documented words.
struct Failure {
    reason: Reason,
    text: Cow<'static, str>,
    retry_after: Duration,
}

impl Failure {
    fn unreachable(error: reqwest::Error) -> Self {
        Self {
            reason: Reason::ProviderUnreachable,
            text: describe(error).into(),
            retry_after: Duration::ZERO,
        }
    }

    /// Parses a Huawei HMS OAuth error body (`{"error": 1101, "sub_error": 12304}` or
    /// `{"error": 1203}`). Returns `None` when the body does not carry a numeric Huawei error code.
    fn from_hms_error(answer: &Answer, now: Millis) -> Option<Self> {
        #[derive(Deserialize)]
        struct HmsOAuthError {
            error: u32,
            #[serde(default)]
            sub_error: Option<u32>,
        }

        let body: HmsOAuthError = serde_json::from_slice(&answer.body).ok()?;
        let retry_after = retry_after(&answer.headers, now).unwrap_or_default();
        // Sub-codes 12304, 20002, 20003, 20171, 20172 are wrong credentials; error 1203 (except
        // sub-code 12304) is a temporary internal error of Huawei's OAuth service.
        let is_bad_credentials =
            matches!(body.sub_error, Some(12304 | 20002 | 20003 | 20171 | 20172));
        let (reason, text) = if is_bad_credentials {
            let sub = body.sub_error.expect("matched Some");
            (
                Reason::CredentialsRefused,
                Cow::Owned(format!("hms oauth error {}/{sub}", body.error)),
            )
        } else if body.error == 1203 {
            (Reason::ProviderUnavailable, Cow::Borrowed("hms oauth 1203"))
        } else if body.error == 1101 {
            (Reason::CredentialsRefused, Cow::Borrowed("hms oauth 1101"))
        } else {
            return None;
        };
        Some(Self {
            reason,
            text,
            retry_after,
        })
    }

    fn refused(answer: &Answer, now: Millis) -> Self {
        if let Some(hms) = Self::from_hms_error(answer, now) {
            return hms;
        }

        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Refused {
            error: Box<str>,
            error_description: Box<str>,
        }

        let refused: Refused = serde_json::from_slice(&answer.body).unwrap_or_default();
        let status = answer.status;
        let is_temporary = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
        let entra = ENTRA_ERRORS
            .iter()
            .copied()
            .find(|prefix| refused.error_description.starts_with(prefix));
        let word = entra.or_else(|| documented(GOOGLE_ERRORS, &refused.error));
        let is_about_time = refused.error_description.contains("short-lived");
        Self {
            reason: if is_temporary {
                Reason::ProviderUnavailable
            } else {
                Reason::CredentialsRefused
            },
            text: match word {
                Some("invalid_grant") if is_about_time => {
                    "invalid_grant, because the clock of this server is wrong".into()
                }
                word => words_of(word, answer),
            },
            retry_after: retry_after(&answer.headers, now).unwrap_or_default(),
        }
    }
}

/// Where Google gives tokens.
enum Google {
    Http(reqwest::Client),
    #[cfg(test)]
    Fake(Box<dyn Fn() -> Option<Answer> + Send + Sync>),
}

impl Google {
    async fn ask(&self, url: &Url, form: String) -> Result<Answer, Failure> {
        let http = match self {
            Self::Http(http) => http,
            #[cfg(test)]
            Self::Fake(answer) => {
                return answer().ok_or(Failure {
                    reason: Reason::ProviderUnreachable,
                    text: "no connection".into(),
                    retry_after: Duration::ZERO,
                });
            }
        };
        let request = http
            .post(url.clone())
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form)
            .timeout(GOOGLE_TIMEOUT);
        let mut response = request.send().await.map_err(Failure::unreachable)?;
        let body = read_start(&mut response, MAX_GOOGLE_ANSWER_BYTES).await;
        let body = body.map_err(Failure::unreachable)?;
        Ok(Answer {
            status: response.status(),
            headers: mem::take(response.headers_mut()),
            body: body.into(),
        })
    }
}

/// Builds an APNs `authorization: bearer <JWT>` header using the shared 30-minute window so all
/// connections and channel management requests produce identical claims.
pub(super) fn apns_authorization(team_id: &str, key: &ApnsKey, now: Millis) -> HeaderValue {
    apple_token(team_id, key, now, false).access.authorization
}

/// Apple wants a new token after 20 to 60 minutes, see
/// <https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns>.
/// Its time is that of the last half hour, so that all nodes make the same claims.
fn apple_token(team_id: &str, key: &ApnsKey, now: Millis, is_refused: bool) -> Token {
    const PERIOD: Millis = 30 * MINUTE;

    let period = now - now % PERIOD;
    let time = if is_refused { now } else { period };
    let claims = json!({ "iss": team_id, "iat": time / 1000 });
    let token = key.key.sign(Some(&key.id), &claims);
    let earliest = now + 20 * MINUTE;
    Token {
        access: Access {
            authorization: secret(&format!("bearer {token}")).expect("a JWT is ASCII"),
            of_vapid_keys: Vec::new(),
            valid_until: time + HOUR,
        },
        issued_at: now,
        renew_at: earliest.max(period + PERIOD),
        refresh_from: earliest,
    }
}

/// RFC 8292. Apple wants the same token for at least an hour.
fn vapid_token(config: &WebPushConfig, origin: &str, now: Millis) -> Token {
    let valid_until = now + 12 * HOUR;
    let claims = json!({ "aud": origin, "exp": valid_until / 1000, "sub": config.subject });
    let keys = config.keys.iter().map(|key| {
        let token = key.sign(None, &claims);
        let public_key = BASE64_URL_SAFE_NO_PAD.encode(key.public_key());
        let authorization = secret(&format!("vapid t={token}, k={public_key}"));
        (key.public_key(), authorization.expect("a JWT is ASCII"))
    });
    let of_vapid_keys: Vec<_> = keys.collect();
    Token {
        access: Access {
            authorization: of_vapid_keys[0].1.clone(),
            of_vapid_keys,
            valid_until,
        },
        issued_at: now,
        renew_at: valid_until - HOUR,
        // Another one from the same keys would be refused too.
        refresh_from: Millis::MAX,
    }
}

/// Self-signed PS256 JWT for Huawei HarmonyOS 5+ Push Kit v3. Valid for 1 hour, renewed after 50
/// minutes.
async fn harmonyos_token(config: &HarmonyosConfig, now: Millis) -> Token {
    let iat = now / 1000;
    let claims = json!({
        "aud": "https://oauth-login.cloud.huawei.com/oauth2/v3/token",
        "iss": config.sub_account,
        "iat": iat,
        "exp": iat + 3600,
    });
    let (key, key_id) = (config.key.clone(), config.key_id.clone());
    let token = spawn_blocking(move || key.sign_ps256(Some(&key_id), &claims))
        .await
        .expect("signing does not panic");
    let valid_until = now + HOUR;
    Token {
        access: Access {
            authorization: secret(&format!("Bearer {token}")).expect("a JWT is ASCII"),
            of_vapid_keys: Vec::new(),
            valid_until,
        },
        issued_at: now,
        renew_at: now + 50 * MINUTE,
        refresh_from: now,
    }
}

/// Accepts `expires_in` as either a JSON integer (Google, Huawei, Entra) or a string (WNS docs).
fn deserialize_expires_in<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberOrText {
        Number(u32),
        Text(String),
    }

    match NumberOrText::deserialize(deserializer)? {
        NumberOrText::Number(seconds) => Ok(seconds),
        NumberOrText::Text(text) => text
            .parse()
            .map_err(|_| serde::de::Error::custom("expires_in must be a whole number")),
    }
}

fn form_encode(text: &str) -> String {
    utf8_percent_encode(text, NON_ALPHANUMERIC).to_string()
}

/// A value that is hidden in logs.
fn secret(text: &str) -> Option<HeaderValue> {
    let mut value = HeaderValue::from_str(text).ok()?;
    value.set_sensitive(true);
    Some(value)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    use axum::{Router, extract::Request, http::HeaderMap, routing::post};
    use kitchen_telemetry::testing::{Collector, Logs, serve, url_of};
    use serde_json::Value;
    use tokio::{
        io::AsyncWriteExt,
        time::{Instant, advance, timeout},
    };

    use super::*;
    use crate::{
        config::App,
        crypto::jwt::EcKey,
        message::decode_key,
        providers::testing::{CREATED_AT, answer},
        telemetry::Telemetry,
        testing::APP,
    };

    const DAY: Millis = 24 * HOUR;

    fn app() -> App {
        App::for_tests(APP)
    }

    fn target(provider: ProviderKind, scope: &str) -> TargetKey {
        TargetKey {
            app: APP.into(),
            provider,
            scope: scope.into(),
        }
    }

    fn apps(app: App) -> Apps {
        [(app.name.clone(), Arc::new(app))].into()
    }

    fn clock_from(start: Millis) -> impl Fn() -> Millis + Clone + Send + Sync + 'static {
        let began_at = Instant::now();
        move || start + millis(began_at.elapsed())
    }

    /// Renews the tokens of [`app`] in the background. The clock follows the one of tokio.
    fn start(google: Google, start: Millis) -> (Arc<Renewal>, Shutdown) {
        start_with(app(), google, start)
    }

    fn start_with(app: App, google: Google, start: Millis) -> (Arc<Renewal>, Shutdown) {
        let renewal = Arc::new(Renewal::new(&apps(app), google, clock_from(start)));
        let shutdown = Shutdown::default();
        let (running, stop) = (renewal.clone(), shutdown.clone());
        tokio::spawn(async move { running.run(&stop).await });
        (renewal, shutdown)
    }

    fn no_google() -> Google {
        Google::Fake(Box::new(|| panic!("nobody asks Google")))
    }

    fn granted(token: &str, seconds: u32) -> Option<Answer> {
        let body = json!({ "access_token": token, "expires_in": seconds, "token_type": "Bearer" });
        Some(answer(200, &[], body.to_string()))
    }

    fn denied(error: &str, description: &str) -> Option<Answer> {
        let body = json!({ "error": error, "error_description": description });
        Some(answer(400, &[], body.to_string()))
    }

    async fn next(state: &mut watch::Receiver<AccessState>) -> AccessState {
        state.changed().await.unwrap();
        state.borrow_and_update().clone()
    }

    async fn next_token(state: &mut watch::Receiver<AccessState>) -> Arc<Access> {
        match next(state).await {
            AccessState::Ready(access) => access,
            other => panic!("{other:?}"),
        }
    }

    fn text(access: &Access) -> &str {
        access.authorization.to_str().unwrap()
    }

    /// Header, claims, signed text and signature of a token.
    fn parts(token: &str) -> (Value, Value, &str, Vec<u8>) {
        let decode = |part| BASE64_URL_SAFE_NO_PAD.decode(part).unwrap();
        let read = |part| serde_json::from_slice(&decode(part)).unwrap();
        let (signed, signature) = token.rsplit_once('.').unwrap();
        let (header, claims) = signed.split_once('.').unwrap();
        (read(header), read(claims), signed, decode(signature))
    }

    /// The time in the token of Apple.
    fn time_in(access: &Access) -> Millis {
        let (_, claims, ..) = parts(text(access).strip_prefix("bearer ").unwrap());
        claims["iat"].as_i64().unwrap() * 1000
    }

    #[tokio::test(start_paused = true)]
    async fn signs_a_token_for_apple() {
        let (renewal, _) = start(no_google(), CREATED_AT + 29 * MINUTE);
        let mut state = renewal.watch(&target(ProviderKind::Apns, apns::PRODUCTION));
        assert!(matches!(*state.borrow(), AccessState::Pending));
        let access = next_token(&mut state).await;
        let token = text(&access).strip_prefix("bearer ").unwrap();
        let (header, claims, signed, signature) = parts(token);
        let expected = json!({ "alg": "ES256", "typ": "JWT", "kid": "KEY1234567" });
        assert_eq!(header, expected);
        let expected = json!({ "iss": "TEAM123456", "iat": CREATED_AT / 1000 });
        assert_eq!(claims, expected);
        assert_eq!(access.valid_until, CREATED_AT + HOUR);
        assert!(access.authorization.is_sensitive());
        let key = &renewal.apps[APP].apns.as_ref().unwrap().key.key;
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key.public_key())
            .verify(signed.as_bytes(), &signature)
            .unwrap();
    }

    /// "Refresh your token no more than once every 20 minutes and no less than once every 60 minutes."
    /// <https://developer.apple.com/documentation/usernotifications/establishing-a-token-based-connection-to-apns>
    #[tokio::test(start_paused = true)]
    async fn a_token_for_apple_is_used_for_20_to_60_minutes() {
        for minute in [0, 1, 9, 10, 11, 29] {
            let first_at = CREATED_AT + minute * MINUTE;
            let clock = clock_from(first_at);
            let (renewal, _) = start(no_google(), first_at);
            let mut state = renewal.watch(&target(ProviderKind::Apns, apns::PRODUCTION));
            let mut token = next_token(&mut state).await;
            let mut signed_at = clock();
            while clock() < first_at + DAY {
                let next = next_token(&mut state).await;
                let now = clock();
                assert!(now - signed_at >= 20 * MINUTE, "started at {minute}");
                assert!(now - time_in(&token) <= 51 * MINUTE, "started at {minute}");
                assert!(now < token.valid_until);
                assert_eq!(time_in(&next) % (30 * MINUTE), 0, "all nodes agree");
                (token, signed_at) = (next, now);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_token_for_apple_is_renewed_after_20_minutes() {
        let (logs, _guards) = Logs::collect();
        let clock = clock_from(CREATED_AT);
        let (renewal, _) = start(no_google(), CREATED_AT);
        let target = target(ProviderKind::Apns, apns::SANDBOX);
        let mut state = renewal.watch(&target);
        next_token(&mut state).await;
        sleep(Duration::from_mins(19)).await;
        renewal.refresh(&target, clock());
        sleep(Duration::from_secs(1)).await;
        assert!(!state.has_changed().unwrap(), "it is too new");
        let lines = logs.lines();
        assert!(lines[0].contains("Check the clock"), "{lines:?}");

        sleep(Duration::from_mins(1)).await;
        renewal.refresh(&target, clock());
        let access = next_token(&mut state).await;
        assert_eq!(time_in(&access), clock() / 1000 * 1000, "the time is exact");
        renewal.refresh(&target, clock() - 1);
        sleep(Duration::from_secs(1)).await;
        assert!(!state.has_changed().unwrap(), "it had the token before");
        assert!(logs.lines().is_empty());
        next_token(&mut state).await;
        assert!(clock() >= time_in(&access) + 20 * MINUTE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_clock_that_was_set_back_makes_a_new_token() {
        let set_back = Arc::new(AtomicU32::new(0));
        let clock = {
            let (clock, set_back) = (clock_from(CREATED_AT + DAY), set_back.clone());
            move || clock() - Millis::from(set_back.load(Relaxed)) * HOUR
        };
        let renewal = Renewal::new(&apps(app()), no_google(), clock.clone());
        let shutdown = Shutdown::default();
        let work = async {
            let mut state = renewal.watch(&target(ProviderKind::Apns, apns::PRODUCTION));
            next_token(&mut state).await;
            set_back.store(5, Relaxed);
            let change = timeout(Duration::from_mins(2), next_token(&mut state));
            assert!(time_in(&change.await.unwrap()) <= clock());
        };
        select! {
            () = work => {}
            () = renewal.run(&shutdown) => unreachable!("nobody stops it"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn signs_a_token_with_each_key_for_each_push_service() {
        let mut app = app();
        let keys = &mut app.web_push.as_mut().unwrap().keys;
        keys.push(Arc::new(EcKey::generate()));
        let (renewal, _) = start_with(app, no_google(), CREATED_AT);
        let vapid = |origin| {
            let mut state = renewal.watch(&target(ProviderKind::WebPush, origin));
            async move { next_token(&mut state).await }
        };
        let config = renewal.apps[APP].web_push.as_ref().unwrap();
        for (origin, key) in [
            ("https://web.push.apple.com", 0),
            ("https://push.example:8443", 1),
        ] {
            let access = vapid(origin).await;
            let (public_key, authorization) = &access.of_vapid_keys[key];
            assert!(authorization.is_sensitive());
            let token = authorization.to_str().unwrap();
            let token = token.strip_prefix("vapid t=").unwrap();
            let (token, key) = token.split_once(", k=").unwrap();
            let (header, claims, signed, signature) = parts(token);
            assert_eq!(header, json!({ "alg": "ES256", "typ": "JWT" }));
            let expected = json!({
                "aud": origin,
                "exp": (CREATED_AT + 12 * HOUR) / 1000,
                "sub": config.subject,
            });
            assert_eq!(claims, expected);
            assert_eq!(access.valid_until, CREATED_AT + 12 * HOUR);
            let key: [u8; 65] = decode_key(Some(key)).unwrap();
            assert_eq!(key, *public_key);
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &key)
                .verify(signed.as_bytes(), &signature)
                .unwrap();
        }
    }

    /// <https://www.rfc-editor.org/rfc/rfc8292#section-2.4>
    #[test]
    fn a_token_has_the_form_of_the_example_in_the_standard() {
        const TOKEN: &str = concat!(
            "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9.eyJhdWQiOiJodHRwczovL3B1c2guZXhhbXBsZS5uZXQi",
            "LCJleHAiOjE0NTM1MjM3NjgsInN1YiI6Im1haWx0bzpwdXNoQGV4YW1wbGUuY29tIn0.i3CYb7t4xfxCD",
            "quptFOepC9GAu_HLGkMlMuCGSK2rpiUfnK9ojFwDXb1JrErtmysazNjjvW2L9OkSSHzvoD1oA",
        );
        const KEY: &str = "BA1Hxzyi1RUM1b5wjxsn7nGxAszw2u61m164i3MrAIxHF6YK5h4SDYic-dRuU_RCPCfA5aq9ojSwk5Y2EmClBPs";
        let mut config = app().web_push.unwrap();
        config.subject = "mailto:push@example.com".into();
        let signed_at = 1_453_523_768_000 - 12 * HOUR;
        let ours = vapid_token(&config, "https://push.example.net", signed_at);
        let ours = text(&ours.access).strip_prefix("vapid t=").unwrap();
        let (ours, our_key) = ours.split_once(", k=").unwrap();
        assert_eq!(our_key.len(), KEY.len());
        let is_signed = |token, key: &str| {
            let key: [u8; 65] = decode_key(Some(key)).unwrap();
            let (_, _, signed, signature) = parts(token);
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &key)
                .verify(signed.as_bytes(), &signature)
                .is_ok()
        };
        assert!(is_signed(TOKEN, KEY) && is_signed(ours, our_key));
        let (header, claims, ..) = parts(ours);
        let (expected_header, expected_claims, ..) = parts(TOKEN);
        assert_eq!((header, claims), (expected_header, expected_claims));
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_for_a_push_service_is_used_for_11_hours() {
        let clock = clock_from(CREATED_AT);
        let (renewal, _) = start(no_google(), CREATED_AT);
        let target = target(ProviderKind::WebPush, "https://web.push.apple.com");
        let mut state = renewal.watch(&target);
        let first = next_token(&mut state).await;
        sleep(Duration::from_hours(2)).await;
        renewal.refresh(&target, clock());
        let second = next_token(&mut state).await;
        assert_eq!(clock() - CREATED_AT, 11 * HOUR);
        assert!(clock() < first.valid_until && first.valid_until < second.valid_until);
    }

    /// <https://developers.google.com/identity/protocols/oauth2/service-account#authorizingrequests>
    #[tokio::test]
    async fn logs_in_at_google() {
        let (requests, mut received) = mpsc::unbounded_channel();
        let login = async move |headers: HeaderMap, request: Request| {
            let path = request.uri().path().to_owned();
            let body = axum::body::to_bytes(request.into_body(), 10_000).await;
            let _ = requests.send((path, headers, body.unwrap()));
            r#"{"access_token":"ya29.token","expires_in":3599,"token_type":"Bearer"}"#
        };
        let url = serve(Router::new().route("/token", post(login))).await;
        let mut app = app();
        app.fcm.as_mut().unwrap().token_url = format!("{url}/token").parse().unwrap();
        let config = app.fcm.clone().unwrap();
        let http = Google::Http(reqwest::Client::new());
        let renewal = Renewal::new(&apps(app), http, || CREATED_AT);
        let shutdown = Shutdown::default();
        let mut state = renewal.watch(&target(ProviderKind::Fcm, ""));
        let access = select! {
            access = next_token(&mut state) => access,
            () = renewal.run(&shutdown) => unreachable!("nobody stops it"),
        };
        assert_eq!(text(&access), "Bearer ya29.token");
        assert_eq!(access.valid_until, CREATED_AT + 3_599_000);
        assert!(access.authorization.is_sensitive());

        let (path, headers, body) = received.recv().await.unwrap();
        assert_eq!(path, "/token");
        assert_eq!(headers[CONTENT_TYPE], "application/x-www-form-urlencoded");
        // The same key signs the same text in the same way.
        let claims = json!({
            "iss": "push@shop-example.iam.gserviceaccount.com",
            "scope": "https://www.googleapis.com/auth/firebase.messaging",
            "aud": "https://oauth2.googleapis.com/token",
            "iat": 1_798_761_600,
            "exp": 1_798_765_200,
        });
        let assertion = config.key.sign(Some("0123456789abcdef"), &claims);
        let grant = "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer";
        assert_eq!(body, format!("grant_type={grant}&assertion={assertion}"));
    }

    #[tokio::test]
    async fn reads_no_more_of_an_answer_of_google_than_its_beginning() {
        const LENGTH: usize = 50_000_000;
        let google = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url_of(&google).parse().unwrap();
        let send = async {
            let (mut stream, _) = google.accept().await.unwrap();
            let head = format!("HTTP/1.1 500 Error\r\ncontent-length: {LENGTH}\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            let piece = [b'x'; 10_000];
            let mut sent = 0;
            while sent < LENGTH && stream.write_all(&piece).await.is_ok() {
                sent += piece.len();
            }
            sent
        };
        let http = Google::Http(reqwest::Client::new());
        let (sent, _) = tokio::join!(send, http.ask(&url, String::new()));
        // The buffers of the system also take some of it.
        assert!(sent < LENGTH / 2, "it took {sent} bytes");
    }

    #[tokio::test]
    async fn a_login_that_hangs_delays_no_other_target() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = app();
        app.fcm.as_mut().unwrap().token_url = url_of(&silent).parse().unwrap();
        let http = Google::Http(reqwest::Client::new());
        let renewal = Renewal::new(&apps(app), http, now);
        let shutdown = Shutdown::default();
        let work = async {
            let google = renewal.watch(&target(ProviderKind::Fcm, ""));
            let _open = silent.accept().await.unwrap();
            let mut apple = renewal.watch(&target(ProviderKind::Apns, apns::PRODUCTION));
            next_token(&mut apple).await;
            assert!(matches!(*google.borrow(), AccessState::Pending));
        };
        select! {
            () = work => {}
            () = renewal.run(&shutdown) => unreachable!("nobody stops it"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_of_google_is_renewed_before_it_ends() {
        let clock = clock_from(CREATED_AT);
        for (seconds, expected) in [(3600, 55 * MINUTE), (480, 4 * MINUTE), (0, MINUTE)] {
            let google = Google::Fake(Box::new(move || granted("a", seconds)));
            let (renewal, shutdown) = start(google, CREATED_AT);
            let mut state = renewal.watch(&target(ProviderKind::Fcm, ""));
            next_token(&mut state).await;
            let first_at = clock();
            next_token(&mut state).await;
            assert_eq!(clock() - first_at, expected, "{seconds}");
            shutdown.stop.cancel();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_token_of_google_is_used_until_it_ends() {
        let (logs, _guards) = Logs::collect();
        let clock = clock_from(CREATED_AT);
        let asked = Arc::new(AtomicU32::new(0));
        let google = {
            let (asked, clock) = (asked.clone(), clock.clone());
            Google::Fake(Box::new(move || {
                asked.fetch_add(1, Relaxed);
                match clock() - CREATED_AT {
                    0 => granted("first", 3600),
                    age if age > HOUR + MINUTE => granted("second", 3600),
                    _ => denied("invalid_grant", "Invalid JWT Signature. hunter2"),
                }
            }))
        };
        let (renewal, _) = start(google, CREATED_AT);
        let mut state = renewal.watch(&target(ProviderKind::Fcm, ""));
        assert_eq!(text(&*next_token(&mut state).await), "Bearer first");
        let failed = next(&mut state).await;
        assert!(matches!(
            failed,
            AccessState::Failed(Reason::CredentialsRefused)
        ));
        assert_eq!(clock() - CREATED_AT, HOUR, "not before the first one ended");
        let tries = asked.load(Relaxed) - 1;
        assert!((10..=12).contains(&tries), "each wait is longer: {tries}");

        assert_eq!(text(&*next_token(&mut state).await), "Bearer second");
        assert!(clock() - CREATED_AT < HOUR + 3 * MINUTE);
        let lines = logs.lines();
        assert!(lines[0].contains("invalid_grant"), "{lines:?}");
        assert!(
            !lines.iter().any(|line| line.contains("hunter2")),
            "{lines:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn says_why_there_is_no_token() {
        let unavailable = || Some(answer(503, &[], r#"{"error":"hunter2"}"#));
        let no_token = || Some(answer(200, &[], "{}"));
        let no_header = || granted("a\nb", 3600);
        let short_lived = || {
            denied(
                "invalid_grant",
                "Token must be a short-lived token (60 minutes)",
            )
        };
        type Row = (fn() -> Option<Answer>, Reason, &'static str);
        let rows: [Row; 7] = [
            (|| None, Reason::ProviderUnreachable, "no connection"),
            (unavailable, Reason::ProviderUnavailable, "status 503"),
            (no_token, Reason::ProviderUnavailable, "without a token"),
            (no_header, Reason::ProviderUnavailable, "without a token"),
            (
                || denied("hunter2", "hunter2"),
                Reason::CredentialsRefused,
                "status 400",
            ),
            (
                || denied("invalid_client", ""),
                Reason::CredentialsRefused,
                "invalid_client",
            ),
            (
                short_lived,
                Reason::CredentialsRefused,
                "the clock of this server is wrong",
            ),
        ];
        for (google, reason, words) in rows {
            let (logs, _guards) = Logs::collect();
            let (renewal, shutdown) = start(Google::Fake(Box::new(google)), CREATED_AT);
            let mut state = renewal.watch(&target(ProviderKind::Fcm, ""));
            let failed = next(&mut state).await;
            assert!(
                matches!(failed, AccessState::Failed(actual) if actual == reason),
                "{words}: {failed:?}"
            );
            let lines = logs.lines();
            assert!(
                lines[0].contains(words) && lines[0].contains(APP),
                "{lines:?}"
            );
            assert!(!lines[0].contains("hunter2"), "{lines:?}");
            shutdown.stop.cancel();
        }
    }

    #[tokio::test]
    async fn each_login_is_a_span() {
        let collector = Collector::start().await;
        let telemetry = Telemetry::exported_to(&collector);
        let asked = AtomicU32::new(0);
        let google = Google::Fake(Box::new(move || match asked.fetch_add(1, Relaxed) {
            0 => denied("invalid_grant", "hunter2"),
            _ => granted("a", 3600),
        }));
        let renewal = Renewal {
            metrics: telemetry.metrics(),
            ..Renewal::new(&apps(app()), google, now)
        };
        let config = renewal.apps[APP].fcm.as_ref().unwrap();
        assert!(renewal.ask_google(config).await.is_err());
        assert!(renewal.ask_google(config).await.is_ok());
        telemetry.shutdown().await;
        let spans = &collector.spans()["login"];
        let statuses = spans.iter().map(|span| span.status.clone());
        let mut words: Vec<_> = statuses
            .map(|status| status.unwrap_or_default().message)
            .collect();
        words.sort();
        assert_eq!(words, ["", "invalid_grant"]);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_longer_when_google_asks_for_it() {
        let asked = Arc::new(AtomicU32::new(0));
        let google = {
            let asked = asked.clone();
            Google::Fake(Box::new(move || match asked.fetch_add(1, Relaxed) {
                0 => Some(answer(429, &[("retry-after", "600")], "")),
                _ => granted("a", 3600),
            }))
        };
        let clock = clock_from(CREATED_AT);
        let (renewal, _) = start(google, CREATED_AT);
        let mut state = renewal.watch(&target(ProviderKind::Fcm, ""));
        let failed = next(&mut state).await;
        assert!(matches!(
            failed,
            AccessState::Failed(Reason::ProviderUnavailable)
        ));
        next_token(&mut state).await;
        assert_eq!(clock() - CREATED_AT, 10 * MINUTE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_that_google_refuses_is_renewed_once() {
        let clock = clock_from(CREATED_AT);
        let asked = Arc::new(AtomicU32::new(0));
        let google = {
            let asked = asked.clone();
            Google::Fake(Box::new(move || {
                granted(&asked.fetch_add(1, Relaxed).to_string(), 3600)
            }))
        };
        let (renewal, _) = start(google, CREATED_AT);
        let target = target(ProviderKind::Fcm, "");
        let mut state = renewal.watch(&target);
        next_token(&mut state).await;
        advance(Duration::from_secs(2)).await;
        let sent_at = clock();
        advance(Duration::from_secs(1)).await;
        renewal.refresh(&target, sent_at);
        assert_eq!(text(&*next_token(&mut state).await), "Bearer 1");
        // The answer to another request with the old one.
        renewal.refresh(&target, sent_at + 1);
        sleep(Duration::from_mins(1)).await;
        assert!(!state.has_changed().unwrap());
        renewal.refresh(&target, clock());
        assert_eq!(text(&*next_token(&mut state).await), "Bearer 2");
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_that_google_refuses_is_not_used_until_there_is_a_new_one() {
        let clock = clock_from(CREATED_AT);
        let asked = AtomicU32::new(0);
        let google = Google::Fake(Box::new(move || match asked.fetch_add(1, Relaxed) {
            0 => granted("refused", 3600),
            _ => None,
        }));
        let (renewal, _) = start(google, CREATED_AT);
        let target = target(ProviderKind::Fcm, "");
        let mut state = renewal.watch(&target);
        next_token(&mut state).await;
        advance(Duration::from_secs(1)).await;
        renewal.refresh(&target, clock());
        let failed = next(&mut state).await;
        assert!(matches!(
            failed,
            AccessState::Failed(Reason::ProviderUnreachable)
        ));
        assert!(clock() - CREATED_AT < MINUTE, "{}", clock() - CREATED_AT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_target_has_one_token_until_it_is_forgotten() {
        let (renewal, shutdown) = start(no_google(), CREATED_AT);
        let target = target(ProviderKind::Apns, apns::PRODUCTION);
        let mut state = renewal.watch(&target);
        let first = next_token(&mut state).await;
        let again = renewal.watch(&target);
        assert!(
            matches!(&*again.borrow(), AccessState::Ready(access) if Arc::ptr_eq(access, &first))
        );
        drop(again);

        renewal.forget(&target);
        assert!(state.changed().await.is_err(), "nobody renews it");
        renewal.refresh(&target, CREATED_AT + HOUR);
        let mut state = renewal.watch(&target);
        next_token(&mut state).await;
        shutdown.stop.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn a_target_without_credentials_fails() {
        let renewal = Renewal::new(&apps(App::bare(APP)), no_google(), || CREATED_AT);
        let shutdown = Shutdown::default();
        for provider in ProviderKind::ALL {
            let mut state = renewal.watch(&target(*provider, ""));
            let state = select! {
                state = next(&mut state) => state,
                () = renewal.run(&shutdown) => unreachable!("nobody stops it"),
            };
            assert!(matches!(
                state,
                AccessState::Failed(Reason::ProviderNotConfigured)
            ));
        }
    }

    #[tokio::test]
    async fn renews_until_the_node_stops() {
        for tokens in [
            AccessTokens::new(&apps(app()), reqwest::Client::new(), Metrics::default()),
            AccessTokens::always_ready(),
        ] {
            let shutdown = Shutdown::default();
            let mut running = Box::pin(tokens.renew(&shutdown));
            assert!(futures_util::poll!(&mut running).is_pending());
            shutdown.stop.cancel();
            running.await;
        }
    }

    #[test]
    fn the_log_shows_no_token() {
        let access = super::super::testing::access();
        assert_eq!(format!("{access:?}"), "Access(hidden)");
        let value = secret("Bearer hunter2").unwrap();
        assert!(!format!("{value:?}").contains("hunter2"));
    }

    #[tokio::test]
    async fn logs_in_at_hms_with_client_credentials() {
        let (requests, mut received) = mpsc::unbounded_channel();
        let login = async move |headers: HeaderMap, request: Request| {
            let path = request.uri().path().to_owned();
            let body = axum::body::to_bytes(request.into_body(), 10_000).await;
            let _ = requests.send((path, headers, body.unwrap()));
            r#"{"access_token":"hms.access.1","expires_in":3600,"token_type":"Bearer"}"#
        };
        let url = serve(Router::new().route("/oauth2/v3/token", post(login))).await;
        let mut app = app();
        app.hms = Some(crate::config::HmsConfig {
            client_id: "100200300".into(),
            client_secret: Secret::new("s3cr3t+val"),
            max_connections: std::num::NonZeroU32::new(8).unwrap(),
            url: "https://push-api.cloud.huawei.com".parse().unwrap(),
            token_url: format!("{url}/oauth2/v3/token").parse().unwrap(),
        });
        let http = Google::Http(reqwest::Client::new());
        let renewal = Renewal::new(&apps(app), http, || CREATED_AT);
        let shutdown = Shutdown::default();
        let mut state = renewal.watch(&target(ProviderKind::Hms, ""));
        let access = select! {
            access = next_token(&mut state) => access,
            () = renewal.run(&shutdown) => unreachable!("nobody stops it"),
        };
        assert_eq!(text(&access), "Bearer hms.access.1");
        assert_eq!(access.valid_until, CREATED_AT + 3_600_000);
        assert!(access.authorization.is_sensitive());

        let (path, headers, body) = received.recv().await.unwrap();
        assert_eq!(path, "/oauth2/v3/token");
        assert_eq!(headers[CONTENT_TYPE], "application/x-www-form-urlencoded");
        assert_eq!(
            body,
            "grant_type=client_credentials&client_id=100200300&client_secret=s3cr3t%2Bval"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hms_token_is_shared_and_renewed_once_for_concurrent_callers() {
        let clock = clock_from(CREATED_AT);
        let asked = Arc::new(AtomicU32::new(0));
        let oauth = {
            let asked = asked.clone();
            Google::Fake(Box::new(move || {
                let n = asked.fetch_add(1, Relaxed) + 1;
                granted(&format!("hms-{n}"), 3600)
            }))
        };
        let mut app = app();
        app.hms = Some(crate::config::HmsConfig {
            client_id: "100200300".into(),
            client_secret: Secret::new("hms-test-secret"),
            max_connections: std::num::NonZeroU32::new(8).unwrap(),
            url: "https://push-api.cloud.huawei.com".parse().unwrap(),
            token_url: "https://oauth-login.cloud.huawei.com/oauth2/v3/token"
                .parse()
                .unwrap(),
        });
        let (renewal, shutdown) = start_with(app, oauth, CREATED_AT);
        let target = target(ProviderKind::Hms, "");
        let mut watcher_a = renewal.watch(&target);
        let mut watcher_b = renewal.watch(&target);
        let first_a = next_token(&mut watcher_a).await;
        let first_b = next_token(&mut watcher_b).await;
        assert!(Arc::ptr_eq(&first_a, &first_b));
        assert_eq!(asked.load(Relaxed), 1);

        // Two concurrent requests fail with the old token -> only one refresh runs.
        advance(Duration::from_secs(2)).await;
        let sent_at = clock();
        advance(Duration::from_secs(1)).await;
        renewal.refresh(&target, sent_at);
        renewal.refresh(&target, sent_at);
        let second_a = next_token(&mut watcher_a).await;
        let second_b = next_token(&mut watcher_b).await;
        assert!(Arc::ptr_eq(&second_a, &second_b));
        assert_eq!(text(&second_a), "Bearer hms-2");
        sleep(Duration::from_secs(5)).await;
        assert_eq!(asked.load(Relaxed), 2);
        shutdown.stop.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn handles_hms_oauth_error_codes() {
        for (status, body, expected) in [
            (
                400,
                r#"{"error":1101,"sub_error":12304,"error_description":"invalid client_secret"}"#,
                Reason::CredentialsRefused,
            ),
            (
                200,
                r#"{"error":1101,"sub_error":20003,"error_description":"unknown client_id"}"#,
                Reason::CredentialsRefused,
            ),
            (
                400,
                r#"{"error":1203,"sub_error":12304,"error_description":"bad secret"}"#,
                Reason::CredentialsRefused,
            ),
            (
                400,
                r#"{"error":1203,"sub_error":99999,"error_description":"internal"}"#,
                Reason::ProviderUnavailable,
            ),
        ] {
            let mut app = app();
            app.hms = Some(crate::config::HmsConfig {
                client_id: "100200300".into(),
                client_secret: Secret::new("hms-test-secret"),
                max_connections: std::num::NonZeroU32::new(8).unwrap(),
                url: "https://push-api.cloud.huawei.com".parse().unwrap(),
                token_url: "https://oauth-login.cloud.huawei.com/oauth2/v3/token"
                    .parse()
                    .unwrap(),
            });
            let oauth = Google::Fake(Box::new(move || Some(answer(status, &[], body))));
            let (renewal, shutdown) = start_with(app, oauth, CREATED_AT);
            let mut state = renewal.watch(&target(ProviderKind::Hms, ""));
            let failed = next(&mut state).await;
            assert!(
                matches!(failed, AccessState::Failed(actual) if actual == expected),
                "{body}: {failed:?}"
            );
            shutdown.stop.cancel();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn signs_and_renews_harmonyos_ps256_jwt() {
        let clock = clock_from(CREATED_AT);
        let mut app = app();
        let key = Arc::new(crate::crypto::jwt::RsaKey::generate());
        app.harmonyos = Some(HarmonyosConfig {
            project_id: "harmony-shop-example".into(),
            key_id: "harmony-key-01".into(),
            sub_account: "100200300400".into(),
            key,
            client_id: None,
            category: "MARKETING".into(),
            receipts: None,
            max_connections: std::num::NonZeroU32::new(8).unwrap(),
            url: "https://push-api.cloud.huawei.com".parse().unwrap(),
        });
        let (renewal, shutdown) = start_with(app, no_google(), CREATED_AT);
        let target = target(ProviderKind::Harmonyos, "");
        let mut state = renewal.watch(&target);
        let first = next_token(&mut state).await;
        let token = text(&first).strip_prefix("Bearer ").unwrap();
        let (header, claims, ..) = parts(token);
        assert_eq!(
            header,
            json!({ "alg": "PS256", "typ": "JWT", "kid": "harmony-key-01" })
        );
        assert_eq!(
            claims,
            json!({
                "aud": "https://oauth-login.cloud.huawei.com/oauth2/v3/token",
                "iss": "100200300400",
                "iat": CREATED_AT / 1000,
                "exp": CREATED_AT / 1000 + 3600,
            })
        );
        assert_eq!(first.valid_until, CREATED_AT + HOUR);
        assert!(first.authorization.is_sensitive());

        // Scheduled renewal happens after 50 minutes.
        let second = next_token(&mut state).await;
        assert_eq!(clock() - CREATED_AT, 50 * MINUTE);
        assert_ne!(text(&first), text(&second));

        // Refusal (80200005) triggers a single immediate re-sign.
        advance(Duration::from_secs(2)).await;
        let sent_at = clock();
        advance(Duration::from_secs(1)).await;
        renewal.refresh(&target, sent_at);
        let third = next_token(&mut state).await;
        assert_ne!(text(&second), text(&third));
        shutdown.stop.cancel();
    }

    #[tokio::test]
    async fn logs_in_at_entra_for_wns_and_accepts_string_expires_in() {
        let (requests, mut received) = mpsc::unbounded_channel();
        let login = async move |headers: HeaderMap, request: Request| {
            let path = request.uri().path().to_owned();
            let body = axum::body::to_bytes(request.into_body(), 10_000).await;
            let _ = requests.send((path, headers, body.unwrap()));
            // WNS documentation shows `expires_in` as a string.
            r#"{"access_token":"wns.entra.1","expires_in":"86399","token_type":"Bearer"}"#
        };
        let url = serve(Router::new().route("/tenant-1/oauth2/v2.0/token", post(login))).await;
        let mut app = app();
        app.wns = Some(crate::config::WnsConfig {
            tenant_id: "tenant-1".into(),
            client_id: "client-id-1".into(),
            client_secret: Secret::new("wns+sec"),
            max_connections: std::num::NonZeroU32::new(8).unwrap(),
            url: None,
            token_url: format!("{url}/tenant-1/oauth2/v2.0/token").parse().unwrap(),
        });
        let http = Google::Http(reqwest::Client::new());
        let renewal = Renewal::new(&apps(app), http, || CREATED_AT);
        let shutdown = Shutdown::default();
        let mut state = renewal.watch(&target(
            ProviderKind::Wns,
            "https://wns2-by3p.notify.windows.com",
        ));
        let access = select! {
            access = next_token(&mut state) => access,
            () = renewal.run(&shutdown) => unreachable!("nobody stops it"),
        };
        assert_eq!(text(&access), "Bearer wns.entra.1");
        assert_eq!(access.valid_until, CREATED_AT + 86_399_000);
        assert!(access.authorization.is_sensitive());

        let (path, headers, body) = received.recv().await.unwrap();
        assert_eq!(path, "/tenant-1/oauth2/v2.0/token");
        assert_eq!(headers[CONTENT_TYPE], "application/x-www-form-urlencoded");
        assert_eq!(
            body,
            "grant_type=client_credentials&client_id=client%2Did%2D1&client_secret=wns%2Bsec\
             &scope=https%3A%2F%2Fwns%2Ewindows%2Ecom%2F%2Edefault"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wns_shares_one_entra_token_across_channel_origins_and_renews_once() {
        let clock = clock_from(CREATED_AT);
        let asked = Arc::new(AtomicU32::new(0));
        let oauth = {
            let asked = asked.clone();
            Google::Fake(Box::new(move || {
                let n = asked.fetch_add(1, Relaxed) + 1;
                granted(&format!("wns-{n}"), 86_399)
            }))
        };
        let mut app = app();
        app.wns = Some(crate::config::WnsConfig {
            tenant_id: "tenant-1".into(),
            client_id: "client-id-1".into(),
            client_secret: Secret::new("wns-test-secret"),
            max_connections: std::num::NonZeroU32::new(8).unwrap(),
            url: None,
            token_url: "https://login.microsoftonline.com/tenant-1/oauth2/v2.0/token"
                .parse()
                .unwrap(),
        });
        let (renewal, shutdown) = start_with(app, oauth, CREATED_AT);
        let origin_a = target(ProviderKind::Wns, "https://wns2-by3p.notify.windows.com");
        let origin_b = target(ProviderKind::Wns, "https://wns2-par02p.notify.windows.com");
        let mut watcher_a = renewal.watch(&origin_a);
        let mut watcher_b = renewal.watch(&origin_b);
        let first_a = next_token(&mut watcher_a).await;
        let first_b = next_token(&mut watcher_b).await;
        assert!(Arc::ptr_eq(&first_a, &first_b));
        assert_eq!(asked.load(Relaxed), 1);

        // Forgetting one channel origin keeps the shared token alive while another uses it.
        renewal.forget(&origin_a);
        drop(watcher_a);

        advance(Duration::from_secs(2)).await;
        let sent_at = clock();
        advance(Duration::from_secs(1)).await;
        renewal.refresh(&origin_b, sent_at);
        let second_b = next_token(&mut watcher_b).await;
        assert_eq!(text(&second_b), "Bearer wns-2");
        assert_eq!(asked.load(Relaxed), 2);

        // Concurrent forget of the last WNS origin removes the entry even before `watcher_b` drops.
        renewal.forget(&origin_b);
        assert!(renewal.entries().is_empty());
        drop(watcher_b);
        shutdown.stop.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn maps_entra_aadsts_errors_without_leaking_description() {
        for code in ENTRA_ERRORS {
            let (logs, _guards) = Logs::collect();
            let mut app = app();
            app.wns = Some(crate::config::WnsConfig {
                tenant_id: "tenant-1".into(),
                client_id: "client-id-1".into(),
                client_secret: Secret::new("wns-test-secret"),
                max_connections: std::num::NonZeroU32::new(8).unwrap(),
                url: None,
                token_url: "https://login.microsoftonline.com/tenant-1/oauth2/v2.0/token"
                    .parse()
                    .unwrap(),
            });
            let body = json!({
                "error": "invalid_client",
                "error_description": format!("{code}: Invalid client secret hunter2"),
            })
            .to_string();
            let oauth = Google::Fake(Box::new(move || Some(answer(401, &[], body.clone()))));
            let (renewal, shutdown) = start_with(app, oauth, CREATED_AT);
            let mut state = renewal.watch(&target(
                ProviderKind::Wns,
                "https://wns2-by3p.notify.windows.com",
            ));
            let failed = next(&mut state).await;
            assert!(matches!(
                failed,
                AccessState::Failed(Reason::CredentialsRefused)
            ));
            let lines = logs.lines();
            assert!(lines[0].contains(code), "{lines:?}");
            assert!(!lines[0].contains("hunter2"), "{lines:?}");
            shutdown.stop.cancel();
        }
    }
}
