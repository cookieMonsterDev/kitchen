use std::{
    sync::{Arc, LazyLock},
    thread,
};

use rcgen::KeyPair;

use super::{App, Gate, eventually};
use crate::sim::{
    Simulator,
    behaviour::{Behaviour, Rule, Service},
    credentials::{
        Credentials, HARMONYOS_RECEIPT_USER, HMS_CLIENT_ID, HMS_CLIENT_SECRET, PRODUCTION_KEY_ID,
        SANDBOX_KEY_ID, TEAM_ID, TOPICS, UBUNTU_TOUCH_APP_ID, WNS_CLIENT_ID, WNS_CLIENT_SECRET,
        WNS_TENANT_ID, application_server_key, harmonyos_receipt_key,
    },
    record::{Keep, Note, Recorded},
    subscription::Subscription,
};

/// Simulator URLs and credentials for optional Phase 5 providers, captured by [`ServerConfig`].
#[derive(Clone, Default)]
pub struct OptionalProviderUrls {
    pub hms: String,
    pub hms_login: String,
    pub harmonyos: String,
    pub ubuntu_touch: String,
    pub wns: String,
    pub wns_login: String,
}

impl OptionalProviderUrls {
    pub fn apply_hms(&self, app: App) -> App {
        app.set("hms", "client_id", HMS_CLIENT_ID)
            .set("hms", "client_secret", HMS_CLIENT_SECRET)
            .set("hms", "url", self.hms.as_str())
            .set(
                "hms",
                "token_url",
                format!("{}/oauth2/v3/token", self.hms_login),
            )
    }

    pub fn apply_harmonyos(&self, app: App) -> App {
        app.set(
            "harmonyos",
            "service_account",
            CREDENTIALS.harmonyos_service_account_file(),
        )
        .set("harmonyos", "url", self.harmonyos.as_str())
        .set("harmonyos.receipts", "user", HARMONYOS_RECEIPT_USER)
        .set("harmonyos.receipts", "key", harmonyos_receipt_key())
    }

    pub fn apply_ubuntu_touch(&self, app: App) -> App {
        app.set("ubuntu_touch", "app_id", UBUNTU_TOUCH_APP_ID).set(
            "ubuntu_touch",
            "url",
            self.ubuntu_touch.as_str(),
        )
    }

    pub fn apply_wns(&self, app: App) -> App {
        app.set("wns", "tenant_id", WNS_TENANT_ID)
            .set("wns", "client_id", WNS_CLIENT_ID)
            .set("wns", "client_secret", WNS_CLIENT_SECRET)
            .set("wns", "url", self.wns.as_str())
            .set(
                "wns",
                "token_url",
                format!("{}/{WNS_TENANT_ID}/oauth2/v2.0/token", self.wns_login),
            )
    }
}

/// Making the RSA key takes long.
static CREDENTIALS: LazyLock<Arc<Credentials>> =
    LazyLock::new(|| Arc::new(Credentials::generate()));

/// Simulated providers, each behind a gate. A request that was wrong fails the test at its end.
pub struct Providers {
    simulator: Simulator,
    pub apns: Gate,
    pub apns_sandbox: Gate,
    pub apns_channels: Gate,
    /// Also has the login of Google.
    pub fcm: Gate,
    pub web_push: Gate,
    /// Has only HTTP/1.1.
    pub small_push_server: Gate,
    pub hms: Gate,
    pub hms_login: Gate,
    pub harmonyos: Gate,
    pub ubuntu_touch: Gate,
    pub wns: Gate,
    pub wns_login: Gate,
}

impl Providers {
    pub async fn start() -> Self {
        let credentials = Arc::clone(&CREDENTIALS);
        let mut simulator = Simulator::new(credentials, Behaviour::default(), Keep::All);
        let local = simulator.listen_locally().await.unwrap();
        let gate = async |url: &str| {
            let (_, port) = url.rsplit_once(':').unwrap();
            Gate::to(port.parse().unwrap()).await
        };
        Self {
            apns: gate(&local.apns).await,
            apns_sandbox: gate(&local.apns_sandbox).await,
            apns_channels: gate(&local.apns_channels).await,
            fcm: gate(&local.fcm).await,
            web_push: gate(&local.web_push).await,
            small_push_server: gate(&local.small_push_server).await,
            hms: gate(&local.hms).await,
            hms_login: gate(&local.hms_login).await,
            harmonyos: gate(&local.harmonyos).await,
            ubuntu_touch: gate(&local.ubuntu_touch).await,
            wns: gate(&local.wns).await,
            wns_login: gate(&local.wns_login).await,
            simulator,
        }
    }

    pub fn optional_urls(&self) -> OptionalProviderUrls {
        OptionalProviderUrls {
            hms: url(&self.hms),
            hms_login: url(&self.hms_login),
            harmonyos: url(&self.harmonyos),
            ubuntu_touch: url(&self.ubuntu_touch),
            wns: url(&self.wns),
            wns_login: url(&self.wns_login),
        }
    }

    /// The configuration of an app with the three Phase 1 providers (APNs, FCM, Web Push).
    /// Optional providers are enabled through `ServerConfig::turn_on`.
    pub fn app(&self) -> App {
        let fcm = url(&self.fcm);
        App::default()
            .set("apns", "team_id", TEAM_ID)
            .set("apns", "topic", TOPICS[0])
            .set("apns", "macos_topic", TOPICS[1])
            .set("apns", "key_id", PRODUCTION_KEY_ID)
            .set("apns", "key", CREDENTIALS.production_key.serialize_pem())
            .set("apns", "sandbox_key_id", SANDBOX_KEY_ID)
            .set(
                "apns",
                "sandbox_key",
                CREDENTIALS.sandbox_key.serialize_pem(),
            )
            // The shortest one, so that tests can wait for it.
            .set("apns", "retry_after", 10)
            .set("apns", "url", url(&self.apns))
            .set("apns", "sandbox_url", url(&self.apns_sandbox))
            .set("apns", "channels_url", url(&self.apns_channels))
            .set("apns", "sandbox_channels_url", url(&self.apns_channels))
            .set("fcm", "service_account", CREDENTIALS.service_account_file())
            .set("fcm", "url", fcm.as_str())
            .set("fcm", "token_url", format!("{fcm}/token"))
            .set("web_push", "subject", "mailto:push@shop.example")
            .set("web_push", "keys", in_config([&CREDENTIALS.vapid_key]))
            .set("web_push", "default_link", "https://shop.example")
    }

    /// The VAPID keys of the app in the configuration: the present one, or also the one before it.
    pub fn both_vapid_keys(&self) -> serde_json::Value {
        in_config([&CREDENTIALS.vapid_key, &CREDENTIALS.old_vapid_key])
    }

    /// The configuration before the site changed its key.
    pub fn old_vapid_key(&self) -> serde_json::Value {
        in_config([&CREDENTIALS.old_vapid_key])
    }

    /// The `applicationServerKey` with which new browsers subscribe.
    pub fn vapid_public_key(&self) -> String {
        application_server_key(&CREDENTIALS.vapid_key)
    }

    pub fn ca_pem(&self) -> &str {
        &CREDENTIALS.ca_pem
    }

    /// The registration of a browser that uses the simulated push service.
    pub fn browser(&self, number: u32) -> serde_json::Value {
        browser_at(&url(&self.web_push), number)
    }

    /// Origin of the simulated Web Push server (`https://<host>:<port>`).
    pub fn web_push_origin(&self) -> String {
        url(&self.web_push)
    }

    /// Origin of the simulated HTTP/1.1-only push server (`https://<host>:<port>`).
    pub fn small_push_server_origin(&self) -> String {
        url(&self.small_push_server)
    }

    /// A UnifiedPush Android registration targeting the simulated Web Push server.
    pub fn unified_push(&self, number: u32) -> serde_json::Value {
        web_push_device("android", &url(&self.web_push), number, None)
    }

    /// A UnifiedPush Android registration targeting the simulated HTTP/1.1-only push server.
    pub fn unified_push_at_small_server(&self, number: u32) -> serde_json::Value {
        web_push_device("android", &url(&self.small_push_server), number, None)
    }

    /// A UnifiedPush Android registration targeting a custom host on the simulated Web Push port.
    pub fn unified_push_of(&self, host: &str, number: u32) -> serde_json::Value {
        let origin = format!("https://{host}:{}", self.web_push.port());
        web_push_device("android", &origin, number, None)
    }

    /// A KaiOS registration (`encoding`: `None` for KaiOS 3/4 `aes128gcm`, `Some("aesgcm")` for
    /// KaiOS 2.5).
    pub fn kaios(&self, number: u32, encoding: Option<&str>) -> serde_json::Value {
        web_push_device("kaios", &url(&self.web_push), number, encoding)
    }

    /// A KaiOS registration targeting a custom host on the simulated Web Push port.
    pub fn kaios_of(&self, host: &str, number: u32, encoding: Option<&str>) -> serde_json::Value {
        let origin = format!("https://{host}:{}", self.web_push.port());
        web_push_device("kaios", &origin, number, encoding)
    }

    /// One that subscribed before the site changed its VAPID key.
    pub fn old_browser(&self, number: u32) -> serde_json::Value {
        let subscription = Subscription::with_old_vapid_key(number.into());
        registration(subscription, &url(&self.web_push))
    }

    /// The same at a server with only HTTP/1.1.
    pub fn browser_at_small_server(&self, number: u32) -> serde_json::Value {
        browser_at(&url(&self.small_push_server), number)
    }

    /// The same at the service with this name of a real one. The port leads to the simulated one.
    pub fn browser_of(&self, host: &str, number: u32) -> serde_json::Value {
        browser_at(&format!("https://{host}:{}", self.web_push.port()), number)
    }

    pub fn behave(&self, behaviour: Behaviour) {
        self.simulator.set_behaviour(behaviour);
    }

    /// Follows these rules, and nothing else but the usual.
    pub fn follow(&self, rules: impl IntoIterator<Item = Rule>) {
        self.behave(Behaviour {
            rules: rules.into_iter().collect(),
            ..Behaviour::default()
        });
    }

    pub fn forget_access_tokens(&self) {
        self.simulator.forget_access_tokens();
    }

    /// All requests to a service so far.
    pub fn requests(&self, service: Service) -> Vec<Recorded> {
        let mut requests = self.simulator.records().requests();
        requests.retain(|request| request.service == service);
        requests
    }

    /// The pushes that a service accepted so far.
    pub fn accepted(&self, service: Service) -> Vec<Recorded> {
        let mut requests = self.requests(service);
        requests.retain(Recorded::is_accepted);
        requests
    }

    /// The pushes for a message that any service accepted so far.
    pub fn accepted_of(&self, message_id: &str) -> Vec<Recorded> {
        let mut requests = self.simulator.records().requests();
        requests.retain(|request| {
            request.message_id.as_deref() == Some(message_id) && request.is_accepted()
        });
        requests
    }

    /// Waits until a service accepted so many pushes.
    pub async fn wait_for(&self, service: Service, count: usize) -> Vec<Recorded> {
        eventually(&format!("{count} pushes to {service:?}"), async || {
            Some(self.accepted(service)).filter(|pushes| pushes.len() >= count)
        })
        .await
    }

    /// How many pushes a provider accepted more than once.
    pub fn repeats(&self) -> u64 {
        let counts = self.simulator.records().counts();
        counts.accepted - counts.different
    }

    /// What was wrong with the requests so far, for tests that expect it.
    pub fn take_notes(&self) -> Vec<Note> {
        self.simulator.records().take_notes()
    }
}

fn url(gate: &Gate) -> String {
    format!("https://{}", gate.address())
}

fn in_config<const COUNT: usize>(keys: [&KeyPair; COUNT]) -> serde_json::Value {
    let keys = keys.map(|key| serde_json::json!({ "private_key": key.serialize_pem() }));
    keys.to_vec().into()
}

fn browser_at(origin: &str, number: u32) -> serde_json::Value {
    registration(Subscription(number.into()), origin)
}

fn web_push_device(
    platform: &str,
    origin: &str,
    number: u32,
    encoding: Option<&str>,
) -> serde_json::Value {
    let subscription = Subscription(number.into()).to_json(origin);
    let mut wp = serde_json::json!({
        "endpoint": subscription["endpoint"],
        "keys": subscription["keys"],
    });
    if let Some(encoding) = encoding {
        wp["encoding"] = serde_json::json!(encoding);
    }
    serde_json::json!({
        "platform": platform,
        "address": { "web_push": wp },
    })
}

fn registration(subscription: Subscription, origin: &str) -> serde_json::Value {
    let subscription = subscription.to_json(origin);
    serde_json::json!({
        "platform": "web",
        "address": {
            "web_push": {
                "endpoint": subscription["endpoint"],
                "keys": subscription["keys"],
            },
        },
    })
}

impl Drop for Providers {
    fn drop(&mut self) {
        let notes = self.take_notes();
        if notes.is_empty() {
            return;
        }
        if thread::panicking() {
            eprintln!("wrong requests: {notes:?}");
        } else {
            panic!("wrong requests: {notes:?}");
        }
    }
}
