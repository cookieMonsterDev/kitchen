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
        Credentials, PRODUCTION_KEY_ID, SANDBOX_KEY_ID, TEAM_ID, TOPICS, application_server_key,
    },
    record::{Keep, Note, Recorded},
    subscription::Subscription,
};

/// Making the RSA key takes long.
static CREDENTIALS: LazyLock<Arc<Credentials>> =
    LazyLock::new(|| Arc::new(Credentials::generate()));

/// Simulated providers, each behind a gate. A request that was wrong fails the test at its end.
pub struct Providers {
    simulator: Simulator,
    pub apns: Gate,
    pub apns_sandbox: Gate,
    /// Also has the login of Google.
    pub fcm: Gate,
    pub web_push: Gate,
    /// Has only HTTP/1.1.
    pub small_push_server: Gate,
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
            fcm: gate(&local.fcm).await,
            web_push: gate(&local.web_push).await,
            small_push_server: gate(&local.small_push_server).await,
            simulator,
        }
    }

    /// The configuration of an app that uses all of them.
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
