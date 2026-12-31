//! Process configuration, read once at startup from environment variables.

mod api_keys;
mod apps;
mod database;
mod features;
mod keys;
mod network;
mod providers;
mod tables;
#[cfg(test)]
mod tests;
mod webhooks;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt::Display,
    net::SocketAddr,
    ops::RangeInclusive,
    sync::Arc,
    time::Duration,
};

use kitchen_config::{ConfigError, EnvReader, listen_addr};
use kitchen_telemetry::TelemetryConfig;
use rustls_pki_types::CertificateDer;
use tracing_subscriber::EnvFilter;

use crate::{model::AppName, transport::AddressPolicy};
use api_keys::ApiKeyEntry;
use apps::AppEntry;
use tables::Names;
use webhooks::WebhookEntry;

pub use api_keys::{ApiKey, Permission};
pub use apps::App;
pub use database::DatabaseConfig;
#[allow(unused_imports)]
pub use features::{
    CampaignsConfig, CategoryConfig, ClearEverywhereConfig, DirectConfig, EncryptionConfig,
    FallbackConfig, Feature, GroupingConfig, KaiosConfig, LimitConfig, LimitPeriod,
    LiveActivitiesConfig, OnlyWhenNeededConfig, QuietAction, QuietHoursConfig, TemplatesConfig,
    TrackingConfig, UnifiedPushConfig,
};
#[allow(unused_imports)]
pub use providers::{
    ApnsConfig, ApnsKey, FcmConfig, HarmonyosConfig, HarmonyosReceipts, HmsConfig,
    UbuntuTouchConfig, WebPushConfig, WnsConfig,
};
pub use webhooks::WebhookConfig;

/// What the names of all variables start with.
pub const PREFIX: &str = "SOUS_PUSH_";

const APPS: &str = "APPS";
const API_KEYS: &str = "API_KEYS";
const WEBHOOKS: &str = "WEBHOOKS";

pub type Apps = BTreeMap<AppName, Arc<App>>;

pub struct Config {
    pub listen_addr: SocketAddr,
    pub database: DatabaseConfig,
    pub apps: Apps,
    pub api_keys: Vec<ApiKey>,
    pub webhooks: Vec<WebhookConfig>,
    pub lease_duration: Duration,
    /// How long the records of finished work are kept.
    pub retention: Duration,
    pub max_concurrent_requests: u32,
    /// Which private addresses devices and webhooks may name.
    pub addresses: AddressPolicy,
    /// Trusted in addition to those of the system.
    pub extra_roots: Vec<CertificateDer<'static>>,
    /// Set when telemetry is exported.
    pub telemetry: Option<TelemetryConfig>,
    pub log_filter: EnvFilter,
    pub shutdown_timeout: Duration,
    /// Variables with the app's prefix that no setting uses, reported once logging works.
    pub unknown_variables: Vec<String>,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_variables(std::env::vars_os())
    }

    fn from_variables(
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, ConfigError> {
        let mut env = EnvReader::new(PREFIX, variables);

        let listen_addr = listen_addr(&mut env);
        let database = database::read(&mut env);
        let addresses = network::read_policy(&mut env);
        let extra_roots = network::read_roots(&mut env);

        let webhooks: Option<BTreeMap<String, WebhookEntry>> = env.toml_or_default(WEBHOOKS);
        let apps: Option<BTreeMap<String, AppEntry>> = env.toml(APPS);
        let api_keys: Option<BTreeMap<String, ApiKeyEntry>> = env.toml(API_KEYS);
        let webhook_names = Names::of(WEBHOOKS, webhooks.as_ref());
        let app_names = Names::of(APPS, apps.as_ref());
        let webhooks = webhooks.and_then(|entries| {
            tables::resolve(&mut env, WEBHOOKS, "webhook", entries, |table, entry| {
                webhooks::resolve(table, entry, &addresses)
            })
        });
        let apps = apps.and_then(|entries| {
            tables::resolve_some(&mut env, APPS, "app", entries, |table, entry| {
                apps::resolve(table, entry, &webhook_names, &addresses)
            })
        });
        let mut hashes = BTreeSet::new();
        let api_keys = api_keys.and_then(|entries| {
            tables::resolve_some(&mut env, API_KEYS, "key", entries, |table, entry| {
                api_keys::resolve(table, entry, &app_names, &mut hashes)
            })
        });

        let lease_duration = seconds(whole_number(&mut env, "LEASE_SECONDS", 30, 5..=300));
        let retention = whole_number(&mut env, "RETENTION_DAYS", 30, 1..=400);
        let max_concurrent_requests =
            whole_number(&mut env, "MAX_CONCURRENT_REQUESTS", 1024, 1..=u32::MAX);
        let shutdown_timeout = whole_number(&mut env, "SHUTDOWN_TIMEOUT_SECONDS", 30, 1..=600);
        let telemetry = TelemetryConfig::read(&mut env);
        let log_filter = parsed(
            &mut env,
            "LOG",
            EnvFilter::new("info"),
            "a filter such as info or sous_push=debug,info",
            |text| text.parse().ok(),
        );

        let (problems, unknown_variables) = env.finish();
        let (Some(apps), Some(api_keys), Some(webhooks), true) =
            (apps, api_keys, webhooks, problems.is_empty())
        else {
            return Err(ConfigError(problems));
        };
        let apps = apps
            .into_iter()
            .map(|app| (app.name.clone(), Arc::new(app)));
        Ok(Self {
            listen_addr,
            database,
            apps: apps.collect(),
            api_keys,
            webhooks,
            lease_duration,
            retention: Duration::from_hours(24 * u64::from(retention)),
            max_concurrent_requests,
            addresses,
            extra_roots,
            telemetry,
            log_filter,
            shutdown_timeout: seconds(shutdown_timeout),
            unknown_variables,
        })
    }
}

fn seconds(number: u32) -> Duration {
    Duration::from_secs(number.into())
}

fn whole_number(
    env: &mut EnvReader,
    name: &str,
    default: u32,
    allowed: RangeInclusive<u32>,
) -> u32 {
    let expected = format!(
        "a whole number from {} to {}",
        allowed.start(),
        allowed.end()
    );
    parsed(env, name, default, expected, |text| {
        text.parse().ok().filter(|number| allowed.contains(number))
    })
}

/// Reads a variable that is no TOML. Unlike `EnvReader::parsed`, its problem says what is expected.
fn parsed<T>(
    env: &mut EnvReader,
    name: &str,
    default: T,
    expected: impl Display,
    parse: impl FnOnce(&str) -> Option<T>,
) -> T {
    let Some(text) = env.optional(name) else {
        return default;
    };
    parse(&text).unwrap_or_else(|| {
        env.problem(name, format!("must be {expected}"));
        default
    })
}

#[cfg(test)]
pub mod testing {
    //! A configuration for the tests of other modules, without reading variables.

    use std::{collections::BTreeSet, num::NonZeroU32, path::Path};

    use aws_lc_rs::digest::{SHA256, digest};
    use kitchen_webhooks::SigningKeys;

    use super::*;
    use crate::{
        crypto::jwt::{EcKey, RsaKey, VerifyingKey},
        testing::APP,
    };

    /// The secret of the API key `backend`, which may do everything for all apps.
    pub const SECRET: &str = "the secret of the backend";

    /// Signs the tokens of apps.
    pub const CLIENT_SECRET: &str = "the secret for the tokens of apps";

    pub const WEBHOOK_SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    impl Config {
        /// Two apps: [`APP`] with all providers and the webhook `main`, and `bare` with nothing. The
        /// keys are new each time.
        pub fn for_tests(database: &Path) -> Self {
            let apps = [App::for_tests(APP), App::bare("bare")];
            let names = apps.iter().map(|app| app.name.clone()).collect();
            Self {
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                database: DatabaseConfig::Sqlite(database.to_owned()),
                apps: apps
                    .into_iter()
                    .map(|app| (app.name.clone(), Arc::new(app)))
                    .collect(),
                api_keys: vec![ApiKey {
                    id: "backend".into(),
                    secret_sha256: hash(SECRET),
                    apps: names,
                    permissions: Permission::ALL.iter().copied().collect(),
                    requests_per_second: None,
                    recipients_per_second: None,
                    messages_per_user_per_minute: None,
                }],
                webhooks: vec![WebhookConfig {
                    name: "main".into(),
                    url: "https://shop.example/push-events".parse().unwrap(),
                    keys: SigningKeys::parse(WEBHOOK_SECRET).unwrap(),
                    events: crate::webhooks::EventFilter::default(),
                }],
                lease_duration: Duration::from_secs(30),
                retention: Duration::from_hours(24 * 30),
                max_concurrent_requests: 1024,
                addresses: AddressPolicy::default(),
                extra_roots: Vec::new(),
                telemetry: None,
                log_filter: EnvFilter::new("info"),
                shutdown_timeout: Duration::from_secs(30),
                unknown_variables: Vec::new(),
            }
        }
    }

    impl App {
        /// An app without a provider, a webhook or a token of its own.
        pub fn bare(name: &str) -> Self {
            Self {
                name: name.into(),
                default_expiry: Duration::from_hours(24),
                time_zone: jiff::tz::TimeZone::UTC,
                webhook: None,
                client_keys: Vec::new(),
                client_origins: BTreeSet::new(),
                categories: BTreeMap::new(),
                campaigns: CampaignsConfig::default(),
                apns: None,
                fcm: None,
                web_push: None,
                hms: None,
                harmonyos: None,
                ubuntu_touch: None,
                wns: None,
                templates: None,
                quiet_hours: None,
                limits: Vec::new(),
                grouping: None,
                live_activities: None,
                only_when_needed: None,
                clear_everywhere: None,
                fallback: None,
                tracking: None,
                encryption: None,
                unified_push: None,
                kaios: None,
                direct: None,
            }
        }

        pub fn for_tests(name: &str) -> Self {
            let connections = |count| NonZeroU32::new(count).unwrap();
            Self {
                webhook: Some("main".into()),
                client_keys: vec![VerifyingKey::from_secret(CLIENT_SECRET).unwrap()],
                client_origins: ["https://shop.example".into()].into(),
                apns: Some(ApnsConfig {
                    team_id: "TEAM123456".into(),
                    topic: "com.example.shop".into(),
                    macos_topic: "com.example.shop.mac".into(),
                    key: ApnsKey {
                        id: "KEY1234567".into(),
                        key: Arc::new(EcKey::generate()),
                    },
                    sandbox_key: None,
                    retry_after: Duration::from_mins(15),
                    max_connections: connections(8),
                    url: providers::APNS_URL.parse().unwrap(),
                    sandbox_url: providers::APNS_SANDBOX_URL.parse().unwrap(),
                    channels_url: providers::APNS_CHANNELS_URL.parse().unwrap(),
                    sandbox_channels_url: providers::APNS_SANDBOX_CHANNELS_URL.parse().unwrap(),
                }),
                fcm: Some(FcmConfig {
                    project_id: "shop-example".into(),
                    client_email: "push@shop-example.iam.gserviceaccount.com".into(),
                    key_id: Some("0123456789abcdef".into()),
                    key: Arc::new(RsaKey::generate()),
                    messages_per_minute: connections(600_000),
                    max_connections: connections(16),
                    url: providers::FCM_URL.parse().unwrap(),
                    token_url: providers::GOOGLE_TOKEN_URL.parse().unwrap(),
                }),
                web_push: Some(WebPushConfig {
                    subject: "mailto:push@shop.example".into(),
                    keys: vec![Arc::new(
                        EcKey::from_base64url(crate::testing::VAPID_KEY.0).unwrap(),
                    )],
                    default_link: Some("https://shop.example".into()),
                }),
                ..Self::bare(name)
            }
        }
    }

    pub fn hash(secret: &str) -> kitchen_config::SecretHash {
        let hash = digest(&SHA256, secret.as_bytes());
        hash.as_ref().try_into().unwrap()
    }
}
