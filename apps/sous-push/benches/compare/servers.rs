//! The servers that can be compared, and all of their configuration.

use std::collections::BTreeMap;

use anyhow::{Context, bail};

use crate::scenarios::{Provider, Scenario};

/// The comparison builds these images.
pub const SERVER_IMAGE: &str = "sous-push-bench:server";
pub const SIMULATOR_IMAGE: &str = "sous-push-bench:simulator";
pub const LOAD_IMAGE: &str = "sous-push-bench:load";

const GORUSH_IMAGE: &str = "appleboy/gorush:1.23.0@sha256:8f6ef6e84e24d8bd391acefc87dfb59456fd5cb8edf6257d6279917948a85504";

/// Also has the program that copies the prepared databases.
pub const POSTGRES_IMAGE: &str =
    "postgres:18.7-alpine@sha256:8b91ad9fee480dd9c050dd82285299bd6922db2a7cf19afb00fdb936ec561ce5";
pub const POSTGRES_PASSWORD: &str = "bench-password";

/// Where the simulated providers write their keys, and the servers read them.
pub const KEYS_DIRECTORY: &str = "/keys";

/// The names of the providers, which lead to the simulated ones.
pub const PROVIDER_NAMES: [&str; 4] = [
    "api.push.apple.com",
    "fcm.googleapis.com",
    "oauth2.googleapis.com",
    "updates.push.services.mozilla.com",
];

/// What the simulated Apple knows.
const TEAM_ID: &str = "TEAM123456";
const KEY_ID: &str = "KEY1234567";
const TOPIC: &str = "com.example.shop";

/// `printf bench-key | sha256sum` prints this hash of the API key that the generator uses.
const API_KEYS: &str = "[bench]
secret_sha256 = \"b0962662e937d44c699c8305d90cbf190b3150c59b13863d1380b5cc3c711bb7\"
apps = [\"bench\"]
permissions = [\"messages:send\", \"users:write\"]
";

/// Requests of Gorush to a provider at the same time. With its default of 100 and answers after 50
/// ms, it would send 2,000 messages in a second at most.
const GORUSH_APNS_REQUESTS: u64 = 4000;
const GORUSH_FCM_REQUESTS: u64 = 3000;

/// The library of Google sends so many of the tokens of a notification at the same time.
const GORUSH_FCM_REQUESTS_OF_WORKER: u64 = 50;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    SousPush,
    SousPushWithPostgres,
    Gorush,
    GorushGrpc,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Server {
    /// As on the command line.
    pub label: String,
    pub kind: Kind,
    pub image: String,
    extra_settings: Vec<(String, String)>,
}

impl Server {
    pub fn parse(label: &str) -> anyhow::Result<Self> {
        let mut parts = label.split('+');
        let name = parts.next().unwrap_or_default();
        let (name, tag) = match name.split_once('@') {
            Some((name, tag)) => (name, Some(tag)),
            None => (name, None),
        };
        let kind = match name {
            "sous-push" => Kind::SousPush,
            "sous-push-postgres" => Kind::SousPushWithPostgres,
            "gorush" => Kind::Gorush,
            "gorush-grpc" => Kind::GorushGrpc,
            _ => bail!(
                "the servers are sous-push, sous-push-postgres, gorush and gorush-grpc, not {name:?}"
            ),
        };
        let image = match (kind, tag) {
            (Kind::SousPush | Kind::SousPushWithPostgres, None) => SERVER_IMAGE.to_owned(),
            (Kind::SousPush | Kind::SousPushWithPostgres, Some(tag)) => {
                format!("sous-push-bench:{tag}")
            }
            (Kind::Gorush | Kind::GorushGrpc, None) => GORUSH_IMAGE.to_owned(),
            (Kind::Gorush | Kind::GorushGrpc, Some(_)) => bail!("Gorush has only one version"),
        };
        let extra_settings = parts.map(|part| {
            let (name, value) = part.split_once('=').context("a setting is NAME=value")?;
            Ok((name.to_owned(), value.to_owned()))
        });
        Ok(Self {
            label: label.to_owned(),
            kind,
            image,
            extra_settings: extra_settings.collect::<anyhow::Result<_>>()?,
        })
    }

    /// For readers.
    pub fn name(&self) -> &str {
        match self.label.as_str() {
            "sous-push" => "sous-push, SQLite",
            "sous-push-postgres" => "sous-push, PostgreSQL",
            "gorush" => "Gorush, HTTP",
            "gorush-grpc" => "Gorush, gRPC",
            label => label,
        }
    }

    pub fn is_gorush(&self) -> bool {
        matches!(self.kind, Kind::Gorush | Kind::GorushGrpc)
    }

    pub fn has_postgres(&self) -> bool {
        self.kind == Kind::SousPushWithPostgres
    }

    pub fn can_run(&self, scenario: &Scenario) -> bool {
        !self.is_gorush() || scenario.is_for_gorush
    }

    /// What the generator has to know: the kind of the server, and its port.
    pub fn target(&self) -> (&'static str, u16) {
        match self.kind {
            Kind::SousPush | Kind::SousPushWithPostgres => ("sous-push", 8080),
            Kind::Gorush => ("gorush", 8088),
            Kind::GorushGrpc => ("gorush-grpc", 9000),
        }
    }

    /// The environment variables, except for the address of the database.
    pub fn settings(&self, scenario: &Scenario) -> BTreeMap<String, String> {
        let settings = if self.is_gorush() {
            gorush_settings(scenario)
        } else {
            sous_push_settings(scenario.provider)
        };
        let settings = settings
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value));
        settings.chain(self.extra_settings.clone()).collect()
    }
}

fn sous_push_settings(provider: Provider) -> Vec<(&'static str, String)> {
    let table = match provider {
        Provider::Apns => format!(
            "[bench.apns]
team_id = \"{TEAM_ID}\"
topic = \"{TOPIC}\"
key_id = \"{KEY_ID}\"
key_file = \"{KEYS_DIRECTORY}/apns.p8\"
"
        ),
        // The default is the quota that a project has at Google, 10,000 in a second. The simulated
        // one has none.
        Provider::Fcm => format!(
            "[bench.fcm]
service_account_file = \"{KEYS_DIRECTORY}/firebase.json\"
messages_per_minute = 60000000
"
        ),
        Provider::WebPush => format!(
            "[bench.web_push]
subject = \"mailto:push@shop.example\"
private_key_file = \"{KEYS_DIRECTORY}/vapid.pem\"
default_link = \"https://shop.example\"
"
        ),
    };
    vec![
        ("SOUS_PUSH_LOG", "error".to_owned()),
        ("SOUS_PUSH_API_KEYS", API_KEYS.to_owned()),
        ("SOUS_PUSH_APPS", table),
        (
            "SOUS_PUSH_EXTRA_CA_FILE",
            format!("{KEYS_DIRECTORY}/ca.pem"),
        ),
        // Their addresses in the network of the comparison are private.
        (
            "SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES",
            PROVIDER_NAMES.join(" "),
        ),
    ]
}

/// From the README of its version 1.23.0 and its source, where the README says nothing.
fn gorush_settings(scenario: &Scenario) -> Vec<(&'static str, String)> {
    let setting = |name, value: &str| (name, value.to_owned());
    // A worker has one notification at a time. For APNs, it sends all of its tokens at once.
    let workers = match scenario.provider {
        Provider::Apns | Provider::WebPush => GORUSH_APNS_REQUESTS / scenario.recipients,
        Provider::Fcm => {
            GORUSH_FCM_REQUESTS / scenario.recipients.min(GORUSH_FCM_REQUESTS_OF_WORKER)
        }
    };
    let provider = match scenario.provider {
        Provider::Apns | Provider::WebPush => vec![
            // It is on by default, and then needs credentials.
            setting("GORUSH_ANDROID_ENABLED", "false"),
            setting("GORUSH_IOS_ENABLED", "true"),
            setting("GORUSH_IOS_KEY_PATH", &format!("{KEYS_DIRECTORY}/apns.p8")),
            setting("GORUSH_IOS_KEY_ID", KEY_ID),
            setting("GORUSH_IOS_TEAM_ID", TEAM_ID),
            setting("GORUSH_IOS_PRODUCTION", "true"),
            setting(
                "GORUSH_IOS_MAX_CONCURRENT_PUSHES",
                &GORUSH_APNS_REQUESTS.to_string(),
            ),
        ],
        Provider::Fcm => vec![
            setting("GORUSH_ANDROID_ENABLED", "true"),
            setting(
                "GORUSH_ANDROID_KEY_PATH",
                &format!("{KEYS_DIRECTORY}/firebase.json"),
            ),
        ],
    };
    let common = vec![
        // Go reads this variable. Gorush has no setting for it.
        setting("SSL_CERT_FILE", &format!("{KEYS_DIRECTORY}/ca.pem")),
        // Otherwise it writes a line for each message.
        setting("GORUSH_LOG_ACCESS_LEVEL", "error"),
        setting("GORUSH_CORE_WORKER_NUM", &workers.to_string()),
        setting("GORUSH_CORE_QUEUE_NUM", "16384"),
        setting("GORUSH_GRPC_ENABLED", "true"),
        setting("GORUSH_GRPC_PORT", "9000"),
    ];
    [common, provider].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario(name: &str) -> Scenario {
        let mut all = Scenario::all(false).into_iter();
        all.find(|scenario| scenario.name == name).unwrap()
    }

    #[test]
    fn reads_a_server() {
        let server = Server::parse("sous-push-postgres@before+SOUS_PUSH_LOG=info").unwrap();
        assert_eq!(server.kind, Kind::SousPushWithPostgres);
        assert_eq!(server.image, "sous-push-bench:before");
        let settings = server.settings(&scenario("single"));
        assert_eq!(settings["SOUS_PUSH_LOG"], "info");
        for label in ["other", "gorush@1", "sous-push+LOG", ""] {
            assert!(Server::parse(label).is_err(), "{label}");
        }
    }

    #[test]
    fn gorush_runs_only_what_it_can_do() {
        let runs = |label: &str, name: &str| Server::parse(label).unwrap().can_run(&scenario(name));
        assert!(runs("gorush", "gorush-apns-many"));
        assert!(runs("sous-push", "gorush-apns-many"));
        assert!(!runs("gorush-grpc", "errors"));
        assert!(runs("sous-push-postgres", "errors"));
    }

    #[test]
    fn gorush_has_as_many_requests_with_each_form() {
        let workers = |name: &str| {
            let settings = Server::parse("gorush").unwrap().settings(&scenario(name));
            settings["GORUSH_CORE_WORKER_NUM"].clone()
        };
        assert_eq!(workers("gorush-apns-many"), "8");
        assert_eq!(workers("gorush-apns-single"), "4000");
        assert_eq!(workers("gorush-fcm-many"), "60");
        assert_eq!(workers("gorush-fcm-single"), "3000");
    }
}
