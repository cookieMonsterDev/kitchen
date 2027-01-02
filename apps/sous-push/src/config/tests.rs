use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::Duration,
};

use rcgen::{KeyPair, PKCS_ECDSA_P256_SHA256, PKCS_RSA_SHA256, RsaKeySize};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{testing::hash, *};
use crate::{message::Environment, testing::APP, webhooks::EventKind};

/// Every field, with the placeholders of the documentation.
const FULL_APPS: &str = r#"[shop]
default_expiry = 86400                  # seconds, 0 to 2419200
webhook = "main"
client_secrets = ["<at least 32 bytes>"]
client_origins = ["https://shop.example"]

[shop.apns]
team_id = "TEAM123456"
topic = "com.example.shop"
macos_topic = "com.example.shop.mac"    # default: topic
key_id = "KEY1234567"
key_file = "/run/secrets/apns.p8"
sandbox_key_id = "KEY7654321"           # only when the sandbox has a key of its own
sandbox_key_file = "/run/secrets/apns-sandbox.p8"
retry_after = 900                       # seconds after 500 and 503
max_connections = 8

[shop.fcm]
service_account_file = "/run/secrets/firebase.json"
messages_per_minute = 600000            # the quota of the project
max_connections = 16

[shop.web_push]
subject = "mailto:push@shop.example"
private_key_file = "/run/secrets/vapid"
default_link = "https://shop.example"

[shop.categories.orders]
name = "Orders"
[shop.categories.price_alerts]
"#;

const FULL_API_KEYS: &str = r#"[backend]
secret_sha256 = "<64 hexadecimal digits>"
apps = ["shop"]
permissions = ["messages:send", "messages:read", "users:read", "users:write"]
requests_per_second = 2000              # default: no limit
recipients_per_second = 50000
messages_per_user_per_minute = 60
"#;

const FULL_WEBHOOKS: &str = r#"[main]
url = "https://shop.example/push-events"
secrets = "whsec_..."                   # several with spaces between them
events = ["message.failed", "device.*"]
"#;

/// The smallest ones that work.
const APPS: &str = "[shop]\n";
const API_KEYS: &str = r#"[backend]
secret_sha256 = "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
apps = ["shop"]
permissions = ["messages:send"]
"#;
const WEBHOOKS: &str = r#"[main]
url = "https://hunter2.example/push-events"
secrets = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw"
"#;

/// That of the example in RFC 8291.
const VAPID_KEY: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";

/// Loads a valid configuration with `changes` applied. An empty value unsets.
fn load(changes: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let mut variables = BTreeMap::from([
        ("DATABASE_PATH", "/data/sous-push.db"),
        ("APPS", APPS),
        ("API_KEYS", API_KEYS),
    ]);
    variables.extend(changes.iter().copied());
    let variables = variables.into_iter();
    Config::from_variables(
        variables.map(|(name, value)| (format!("{PREFIX}{name}").into(), value.into())),
    )
}

/// The only problem of a configuration, without the name of the variable.
fn problem(changes: &[(&str, &str)], variable: &str) -> String {
    let ConfigError(problems) = load(changes).err().expect("this is not valid");
    let [problem] = &problems[..] else {
        panic!("expected one problem: {problems:?}");
    };
    assert!(!problem.contains("hunter2"), "{problem}");
    let name = format!("{PREFIX}{variable} ");
    let problem = problem.strip_prefix(&name);
    problem
        .unwrap_or_else(|| panic!("expected {name}: {problems:?}"))
        .to_owned()
}

fn app(toml: &str) -> App {
    let mut config = load(&[("APPS", toml)]).unwrap();
    Arc::into_inner(config.apps.remove(APP).unwrap()).unwrap()
}

/// The problem with an app that has these fields and tables.
fn app_problem(fields: &str) -> String {
    let problem = problem(&[("APPS", &format!("[shop]\n{fields}"))], "APPS");
    let problem = problem.strip_prefix("app shop: ");
    problem.expect("the problem names the app").to_owned()
}

/// A folder with credentials that are new each time, under the names of the documentation.
fn secrets() -> TempDir {
    let folder = TempDir::new().unwrap();
    let write = |name: &str, text: &str| fs::write(folder.path().join(name), text).unwrap();
    for name in ["apns.p8", "apns-sandbox.p8", "vapid.pem"] {
        write(name, &p256_key());
    }
    write("firebase.json", &service_account(json!({})));
    write("vapid", &format!("{VAPID_KEY}\n"));
    folder
}

fn p256_key() -> String {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    key.serialize_pem()
}

fn harmonyos_service_account() -> String {
    let key = KeyPair::generate_rsa_for(&PKCS_RSA_SHA256, RsaKeySize::_2048).unwrap();
    json!({
        "project_id": "1234567890",
        "key_id": "0123456789abcdef",
        "private_key": key.serialize_pem(),
        "sub_account": "100000001",
    })
    .to_string()
}

fn service_account(changes: Value) -> String {
    let key = KeyPair::generate_rsa_for(&PKCS_RSA_SHA256, RsaKeySize::_2048).unwrap();
    let mut account = json!({
        "type": "service_account",
        "project_id": "shop-example",
        "private_key_id": "0123456789abcdef",
        "private_key": key.serialize_pem(),
        "client_email": "push@shop-example.iam.gserviceaccount.com",
        "token_uri": "https://accounts.google.com/o/oauth2/token",
    });
    for (name, value) in changes.as_object().unwrap() {
        account[name] = value.clone();
    }
    account.to_string()
}

fn in_folder(toml: &str, secrets: &Path) -> String {
    toml.replace("/run/secrets", secrets.to_str().unwrap())
}

#[test]
fn reads_every_field() {
    let secrets = secrets();
    let client_secret = "a secret for the tokens of the shop";
    let apps = in_folder(FULL_APPS, secrets.path());
    let apps = apps.replace("<at least 32 bytes>", client_secret);
    let api_keys = FULL_API_KEYS.replace("<64 hexadecimal digits>", &hex::encode(hash("a")));
    let webhooks = FULL_WEBHOOKS.replace("whsec_...", testing::WEBHOOK_SECRET);
    let variables = [
        ("APPS", &*apps),
        ("API_KEYS", &api_keys),
        ("WEBHOOKS", &webhooks),
    ];
    let config = load(&variables).unwrap();
    assert_eq!(config.unknown_variables, [""; 0]);

    let app = &config.apps[APP];
    assert_eq!(app.default_expiry, Duration::from_hours(24));
    assert_eq!(app.webhook.as_deref(), Some("main"));
    assert_eq!(app.client_keys.len(), 1);
    assert_eq!(app.client_origins, ["https://shop.example".into()].into());
    let categories: Vec<_> = app.categories.keys().map(|name| &**name).collect();
    assert_eq!(categories, ["orders", "price_alerts"]);

    let apns = app.apns.as_ref().unwrap();
    assert_eq!(&*apns.team_id, "TEAM123456");
    assert_eq!(&*apns.topic, "com.example.shop");
    assert_eq!(&*apns.macos_topic, "com.example.shop.mac");
    assert_eq!(&*apns.key_for(Environment::Production).id, "KEY1234567");
    assert_eq!(&*apns.key_for(Environment::Sandbox).id, "KEY7654321");
    assert_eq!(apns.retry_after, Duration::from_mins(15));

    let fcm = app.fcm.as_ref().unwrap();
    assert_eq!(&*fcm.project_id, "shop-example");
    assert_eq!(
        &*fcm.client_email,
        "push@shop-example.iam.gserviceaccount.com"
    );
    assert_eq!(fcm.key_id.as_deref(), Some("0123456789abcdef"));
    // Google wants its own address in the claims, whatever the file names.
    assert_eq!(fcm.token_url.as_str(), providers::GOOGLE_TOKEN_URL);

    let web_push = app.web_push.as_ref().unwrap();
    assert_eq!(&*web_push.subject, "mailto:push@shop.example");
    assert_eq!(web_push.keys.len(), 1);
    assert_eq!(
        web_push.default_link.as_deref(),
        Some("https://shop.example")
    );

    let [key] = &config.api_keys[..] else {
        panic!("there is one key");
    };
    assert_eq!((&*key.id, key.secret_sha256), ("backend", hash("a")));
    assert_eq!(key.apps, [APP.into()].into());
    assert_eq!(key.permissions.len(), 4);
    let limits = [
        key.requests_per_second,
        key.recipients_per_second,
        key.messages_per_user_per_minute,
    ];
    let limits = limits.map(|limit| limit.unwrap().get());
    assert_eq!(limits, [2000, 50_000, 60]);

    let [webhook] = &config.webhooks[..] else {
        panic!("there is one webhook");
    };
    assert_eq!(&*webhook.name, "main");
    assert_eq!(webhook.url.path(), "/push-events");
    assert!(webhook.events.wants(EventKind::DeviceRemoved));
    assert!(!webhook.events.wants(EventKind::MessageExpired));
}

/// The TOML examples of a page, which can be a step of a list.
fn examples(page: &str) -> Vec<String> {
    let blocks = page.split("```toml\n").skip(1);
    let blocks = blocks.map(|rest| rest.split("```").next().unwrap());
    let lines = |block: &str| block.lines().map(str::trim).collect::<Vec<_>>().join("\n");
    blocks.map(lines).collect()
}

/// The setting that an example is about, and the example with values for its placeholders.
fn filled(example: &str, folder: &Path) -> (&'static str, String) {
    let table = example.lines().find_map(|line| line.strip_prefix('['));
    let variable = match table.map(|name| name.trim_start_matches('[')) {
        Some(name) if name.starts_with("shop") => "APPS",
        Some(name) if name.starts_with("backend") => "API_KEYS",
        Some(name) if name.starts_with("main") => "WEBHOOKS",
        _ => panic!("an example of another setting:\n{example}"),
    };
    let files = example
        .lines()
        .filter_map(|line| line.split_once(" = \"/run/secrets/"));
    for (field, name) in files {
        let name = name.trim_end_matches('"');
        let content = match field {
            "service_account_file" if name.contains("harmonyos") => harmonyos_service_account(),
            "service_account_file" => service_account(json!({})),
            "realtime_secrets_file" => testing::WEBHOOK_SECRET.to_owned(),
            _ => p256_key(),
        };
        fs::write(folder.join(name), content).unwrap();
    }
    let client_secret = "a secret for the tokens of the shop";
    let filled = in_folder(example, folder)
        .replace("<at least 32 random characters>", client_secret)
        .replace("<at least 32 random bytes>", client_secret)
        .replace("<64 hexadecimal digits>", &hex::encode(hash("a")))
        .replace("whsec_...", testing::WEBHOOK_SECRET);
    (variable, filled)
}

#[test]
fn the_examples_of_the_documentation_are_valid() {
    let folder = TempDir::new().unwrap();
    let docs =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../sous-docs/src/content/docs/sous-push");
    let mut count = 0;
    for directory in fs::read_dir(docs).unwrap() {
        for page in fs::read_dir(directory.unwrap().path()).unwrap() {
            let page = page.unwrap().path();
            for example in examples(&fs::read_to_string(&page).unwrap()) {
                let example = filled(&example, folder.path());
                // An app can name the webhook of another example.
                let variables = [("WEBHOOKS", WEBHOOKS), (example.0, &example.1)];
                if let Err(ConfigError(problems)) = load(&variables) {
                    panic!("{}: {problems:?}\n{}", page.display(), example.1);
                }
                count += 1;
            }
        }
    }
    assert!(count >= 15, "only {count} examples were found");
}

#[test]
fn the_complete_example_of_the_documentation_has_all_providers() {
    let page =
        include_str!("../../../sous-docs/src/content/docs/sous-push/reference/configuration.md");
    let folder = TempDir::new().unwrap();
    let examples = examples(page).into_iter().take(3);
    let examples: Vec<_> = examples.map(|text| filled(&text, folder.path())).collect();
    let variables: Vec<_> = examples
        .iter()
        .map(|(name, text)| (*name, &**text))
        .collect();
    let config = load(&variables).unwrap();
    let app = &config.apps[APP];
    assert!(app.apns.is_some() && app.fcm.is_some() && app.web_push.is_some());
    assert!(!app.client_keys.is_empty() && !app.categories.is_empty());
    assert_eq!(app.webhook.as_deref(), Some(&*config.webhooks[0].name));
    assert_eq!(&*config.api_keys[0].id, "backend");
}

#[test]
fn applies_defaults() {
    let config = load(&[]).unwrap();
    assert_eq!(config.listen_addr.to_string(), "0.0.0.0:8080");
    assert!(
        matches!(&config.database, DatabaseConfig::Sqlite(path) if path == "/data/sous-push.db")
    );
    assert_eq!(config.lease_duration, Duration::from_secs(30));
    assert_eq!(config.shutdown_timeout, Duration::from_secs(30));
    assert_eq!(config.retention, Duration::from_hours(30 * 24));
    assert_eq!(config.max_concurrent_requests, 1024);
    assert_eq!(config.addresses, AddressPolicy::default());
    assert_eq!(config.log_filter.to_string(), "info");
    assert!(config.webhooks.is_empty() && config.extra_roots.is_empty());
    assert!(config.telemetry.is_none());
    assert!(
        load(&[("OTEL_ENABLED", "true")])
            .unwrap()
            .telemetry
            .is_some()
    );

    let app = &config.apps[APP];
    assert_eq!(app.default_expiry, Duration::from_hours(24));
    assert!(app.webhook.is_none() && app.client_keys.is_empty() && app.categories.is_empty());
    assert!(app.apns.is_none() && app.fcm.is_none() && app.web_push.is_none());
    let key = &config.api_keys[0];
    assert_eq!(key.permissions, [Permission::MessagesSend].into());
    assert!(key.requests_per_second.is_none() && key.messages_per_user_per_minute.is_none());

    let secrets = secrets();
    let providers = r#"[shop.apns]
        team_id = "TEAM123456"
        topic = "com.example.shop"
        key_id = "KEY1234567"
        key_file = "/run/secrets/apns.p8"
        [shop.fcm]
        service_account_file = "/run/secrets/firebase.json"
    "#;
    let app = self::app(&in_folder(providers, secrets.path()));
    let apns = app.apns.unwrap();
    assert_eq!(apns.macos_topic, apns.topic);
    assert_eq!(&*apns.key_for(Environment::Sandbox).id, "KEY1234567");
    assert_eq!(apns.retry_after, Duration::from_mins(15));
    assert_eq!(apns.max_connections.get(), 8);
    assert_eq!(apns.url.as_str(), "https://api.push.apple.com/");
    assert_eq!(
        apns.sandbox_url.as_str(),
        "https://api.sandbox.push.apple.com/"
    );
    let fcm = app.fcm.unwrap();
    assert_eq!(fcm.messages_per_minute.get(), 600_000);
    assert_eq!(fcm.max_connections.get(), 16);
    assert_eq!(fcm.url.as_str(), "https://fcm.googleapis.com/");
}

#[test]
fn lists_all_problems_at_once_without_values() {
    let changes = [
        ("LISTEN_ADDR", "hunter2"),
        ("DATABASE_PATH", "hunter2.db"),
        ("APPS", "[shop]\nwebhook = 'hunter2'"),
        (
            "API_KEYS",
            "[backend]\nsecret_sha256 = 'hunter2'\napps = []\npermissions = []",
        ),
        (
            "WEBHOOKS",
            "[main]\nurl = 'hunter2'\nsecrets = 'hunter2'\nevents = ['hunter2']",
        ),
        ("LEASE_SECONDS", "hunter2"),
        ("SHUTDOWN_TIMEOUT_SECONDS", "0"),
        ("RETENTION_DAYS", "0"),
        ("MAX_CONCURRENT_REQUESTS", "0"),
        ("ALLOWED_PRIVATE_ADDRESSES", "hunter2/24"),
        ("EXTRA_CA_FILE", "/hunter2"),
        ("LOG", "sous_push=hunter2"),
        ("OTEL_ENABLED", "hunter2"),
        ("OTEL_HEADERS", "hunter2"),
    ];
    let message = load(&changes).err().unwrap().to_string();
    for (name, _) in changes {
        assert!(
            message.contains(&format!("- {PREFIX}{name} ")),
            "{name}: {message}"
        );
    }
    // Three for the key, and three for the webhook.
    assert_eq!(
        message.matches("\n  - ").count(),
        changes.len() + 4,
        "{message}"
    );
    assert!(!message.contains("hunter2"), "{message}");
}

#[test]
fn needs_an_app_and_a_key_to_use_it() {
    assert_eq!(problem(&[("API_KEYS", "")], "API_KEYS"), "is required");
    assert_eq!(problem(&[("APPS", "")], "APPS"), "is required");
    let changes = [("APPS", "# none yet")];
    let ConfigError(problems) = load(&changes).err().unwrap();
    assert_eq!(
        problems[0],
        "SOUS_PUSH_APPS needs a table for at least one app"
    );
    let expected = "needs a table for at least one key";
    assert_eq!(problem(&[("API_KEYS", "# none yet")], "API_KEYS"), expected);
}

#[test]
fn limits_numbers() {
    for (name, min, max) in [
        ("LEASE_SECONDS", 5, 300),
        ("SHUTDOWN_TIMEOUT_SECONDS", 1, 600),
        ("RETENTION_DAYS", 1, 400),
        ("MAX_CONCURRENT_REQUESTS", 1, u32::MAX),
    ] {
        for allowed in [min, max] {
            assert!(load(&[(name, &allowed.to_string())]).is_ok(), "{name}");
        }
        for refused in [u64::from(min) - 1, u64::from(max) + 1] {
            let expected = format!("must be a whole number from {min} to {max}");
            assert_eq!(problem(&[(name, &refused.to_string())], name), expected);
        }
    }
    let config = load(&[("LEASE_SECONDS", "10"), ("RETENTION_DAYS", "7")]).unwrap();
    assert_eq!(config.lease_duration, Duration::from_secs(10));
    assert_eq!(config.retention, Duration::from_hours(7 * 24));
    assert_eq!(
        problem(&[("LOG", "sous_push=hunter2")], "LOG"),
        "must be a filter such as info or sous_push=debug,info"
    );
}

#[test]
fn reads_every_setting_from_a_file_too() {
    let folder = TempDir::new().unwrap();
    let path = folder.path().join("apps.toml");
    fs::write(&path, "[blog]").unwrap();
    let changes = [
        ("APPS", ""),
        ("APPS_FILE", path.to_str().unwrap()),
        ("API_KEYS", &API_KEYS.replace("shop", "blog")),
    ];
    assert!(load(&changes).unwrap().apps.contains_key("blog"));
}

#[test]
fn reports_variables_that_it_does_not_know() {
    let config = load(&[("RETENTION_DAY", "7")]).unwrap();
    assert_eq!(config.unknown_variables, ["SOUS_PUSH_RETENTION_DAY"]);
}

#[test]
fn keeps_the_state_in_a_file_or_on_a_server() {
    for path in [":memory:", "file::memory:", "hunter2.db"] {
        let problem = problem(&[("DATABASE_PATH", path)], "DATABASE_PATH");
        assert_eq!(problem, "must be an absolute path");
    }
    let problem_without = problem(&[("DATABASE_PATH", "")], "DATABASE_PATH");
    assert_eq!(problem_without, "is required");

    let url = "postgres://sous:hunter2@db.example.com/push?sslmode=verify-full";
    let config = load(&[("DATABASE_URL", url)]).unwrap();
    assert!(matches!(&config.database, DatabaseConfig::Postgres(found) if found.expose() == url));
    assert!(!format!("{:?}", config.database).contains("hunter2"));
    assert_eq!(config.unknown_variables, [""; 0]);
    for url in [
        "mysql://sous:hunter2@db.example.com/push",
        "/data/hunter2.db",
        "postgres://sous:hunter2#@db.example.com/push",
        "postgres://sous@db.example.com/push?password=hunter2",
    ] {
        let problem = problem(&[("DATABASE_URL", url)], "DATABASE_URL");
        assert!(problem.starts_with("must be a URL such as postgres://"));
    }
}

#[test]
fn trusts_more_certificates() {
    let folder = TempDir::new().unwrap();
    let path = folder.path().join("ca.pem");
    let load = |text: &str| {
        fs::write(&path, text).unwrap();
        self::load(&[("EXTRA_CA_FILE", path.to_str().unwrap())])
    };
    let certificate = || {
        let key = rcgen::generate_simple_self_signed(["ca.example".to_owned()]);
        key.unwrap().cert.pem()
    };
    let two = format!("{}{}", certificate(), certificate());
    assert_eq!(load(&two).unwrap().extra_roots.len(), 2);

    let broken = "-----BEGIN CERTIFICATE-----\naHVudGVyMg==\n-----END CERTIFICATE-----";
    let half = "-----BEGIN CERTIFICATE-----\nhunter2";
    for wrong in [
        "hunter2",
        &p256_key(),
        broken,
        half,
        &format!("{two}{broken}"),
    ] {
        let ConfigError(problems) = load(wrong).err().unwrap();
        let expected = "SOUS_PUSH_EXTRA_CA must have certificates in PEM";
        assert!(problems[0].starts_with(expected), "{problems:?}");
        assert!(!problems[0].contains("hunter2"), "{problems:?}");
    }
    let ConfigError(problems) = self::load(&[("EXTRA_CA", "hunter2")]).err().unwrap();
    assert!(
        problems[0].starts_with("SOUS_PUSH_EXTRA_CA must have certificates in PEM"),
        "{problems:?}"
    );
}

#[test]
fn validates_quiet_hours_limits_categories_and_path_ids() {
    // quiet_hours rejects from == to and invalid category names even when categories is empty.
    for (toml, needle) in [
        (
            "[shop.quiet_hours]\nfrom = \"22:00\"\nto = \"22:00\"",
            "different times",
        ),
        (
            "[shop.quiet_hours]\nfrom = \"22:00\"\nto = \"07:00\"\ncategories = [\"BAD CAT!\"]",
            "categories must have names",
        ),
        (
            "[[shop.limits]]\nname = \"cap\"\ncategory = \"BAD CAT!\"\nmessages = 1\nper = \"day\"",
            "category must have",
        ),
        (
            "[shop.wns]\ntenant_id = \"..\"\nclient_id = \"cid\"\nclient_secret = \"sec\"",
            "tenant_id",
        ),
        (
            "[shop.hms]\nclient_id = \".\"\nclient_secret = \"sec\"",
            "client_id",
        ),
    ] {
        let ConfigError(problems) = load(&[("APPS", toml)]).err().unwrap();
        assert!(
            problems.iter().any(|p| p.contains(needle)),
            "expected `{needle}` in {problems:?}"
        );
    }
}

#[test]
fn names_have_few_kinds_of_characters() {
    let long = "a".repeat(32);
    assert!(load(&[("APPS", &format!("[shop]\n[{long}]\n[shop-2]"))]).is_ok());
    let expected = "has a table whose name is not 1 to 32 characters from a-z, 0-9 and -";
    for name in [
        "Hunter2",
        "hunter2_",
        "'hunter2 '",
        "''",
        &format!("{long}a"),
    ] {
        let apps = format!("[shop]\n[{name}]");
        assert_eq!(problem(&[("APPS", &apps)], "APPS"), expected);
        let api_keys = API_KEYS.replace("backend", name);
        assert_eq!(problem(&[("API_KEYS", &api_keys)], "API_KEYS"), expected);
        let webhooks = WEBHOOKS.replace("main", name);
        assert_eq!(problem(&[("WEBHOOKS", &webhooks)], "WEBHOOKS"), expected);
    }
    app("[shop.categories.price_alerts-2]");
    let problem = app_problem("[shop.categories.'hunter2 ']");
    assert!(
        problem.starts_with("categories must have names of 1 to 32"),
        "{problem}"
    );
    let problem = app_problem("[shop.categories.orders]\nname = ' '");
    assert_eq!(problem, "categories has a category whose name is empty");
}

/// Among them those of later phases, which would otherwise be ignored without a word.
#[test]
fn refuses_unknown_fields_with_their_line() {
    for (variable, toml, line) in [
        (
            "APPS",
            "[shop]\nhunter2 = 1",
            "line 2: expected one of `default_expiry`, `webhook`",
        ),
        (
            "APPS",
            "[shop]\n[shop.templates]\nhunter2 = 'en'",
            "line 2: expected one of `default_expiry`",
        ),
        (
            "APPS",
            "[shop]\n[[shop.limits]]\nname = 'hunter2'",
            "line 2: expected one of `default_expiry`",
        ),
        (
            "APPS",
            "[shop.categories.news]\ndefault = 'hunter2'",
            "line 2: expected `name`",
        ),
        (
            "APPS",
            "[shop.apns]\nhunter2 = 1",
            "line 2: expected one of `team_id`",
        ),
        (
            "APPS",
            "[shop.fcm]\nhunter2 = 1",
            "line 2: expected one of `service_account`",
        ),
        (
            "APPS",
            "[shop.web_push]\nhunter2 = 1",
            "line 2: expected one of `subject`",
        ),
        (
            "APPS",
            "[[shop.web_push.keys]]\nhunter2 = 1",
            "line 2: expected `private_key` or",
        ),
        (
            "API_KEYS",
            "[backend]\nhunter2 = 1",
            "line 2: expected one of `secret_sha256`",
        ),
        (
            "WEBHOOKS",
            "[main]\nhunter2 = 1",
            "line 2: expected one of `url`, `secrets`",
        ),
        (
            "API_KEYS",
            "[backend]",
            "line 1: missing field `secret_sha256`",
        ),
        (
            "APPS",
            "[shop.fcm]\nmax_connections = 0",
            "line 2: expected a whole number from 1",
        ),
        (
            "APPS",
            "[shop]\nclient_secrets = ['']",
            "line 2: expected a non-empty string",
        ),
    ] {
        let problem = problem(&[(variable, toml)], variable);
        assert!(problem.starts_with(line), "{toml}: {problem}");
    }
}

#[test]
fn an_app_names_a_webhook_that_exists() {
    let app = "[shop]\nwebhook = 'main'";
    let config = load(&[("APPS", app), ("WEBHOOKS", WEBHOOKS)]).unwrap();
    assert_eq!(config.apps[APP].webhook.as_deref(), Some("main"));

    let other = "[shop]\nwebhook = 'hunter2'";
    let problem = |webhooks| problem(&[("APPS", other), ("WEBHOOKS", webhooks)], "APPS");
    let expected = "app shop: webhook can only name tables of SOUS_PUSH_WEBHOOKS, which has ";
    assert_eq!(problem(WEBHOOKS), format!("{expected}main"));
    assert_eq!(problem(""), format!("{expected}none"));

    // One mistake gives one problem.
    let broken = "[main]\nsecrets = 'hunter2'";
    let changes = [("APPS", app), ("WEBHOOKS", broken)];
    let problem = self::problem(&changes, "WEBHOOKS");
    assert_eq!(problem, "line 1: missing field `url`");
}

#[test]
fn a_message_expires_within_four_weeks() {
    for seconds in [0, 2_419_200] {
        let app = app(&format!("[shop]\ndefault_expiry = {seconds}"));
        assert_eq!(app.default_expiry, Duration::from_secs(seconds));
    }
    let problem = app_problem("default_expiry = 2419201");
    assert_eq!(problem, "default_expiry must be from 0 to 2419200 seconds");
}

#[test]
fn reads_what_checks_the_tokens_of_apps() {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let secret = "hunter2".repeat(5);
    let public_key = key.public_key_pem();
    let app = app(&format!(
        "[shop]\nclient_secrets = ['{secret}', '{secret}']\nclient_public_keys = ['''{public_key}''']"
    ));
    assert_eq!(app.client_keys.len(), 3);

    let short = &secret[..31];
    let problem = app_problem(&format!("client_secrets = ['{secret}', '{short}']"));
    assert_eq!(
        problem,
        "client_secrets at position 2 must have at least 32 bytes"
    );
    let other_curve = KeyPair::generate().unwrap().public_key_pem();
    for wrong in ["hunter2", &key.serialize_pem(), &other_curve] {
        let problem = app_problem(&format!("client_public_keys = ['''{wrong}''']"));
        let expected = "client_public_keys at position 1 must be a P-256 key in PEM";
        assert!(problem.starts_with(expected), "{problem}");
    }
}

#[test]
fn reads_origins_as_browsers_send_them() {
    for (text, origin) in [
        ("https://shop.example", "https://shop.example"),
        ("HTTPS://Shop.Example:443/", "https://shop.example"),
        ("http://localhost:3000", "http://localhost:3000"),
        ("https://[::1]:8443", "https://[::1]:8443"),
        ("capacitor://localhost", "capacitor://localhost"),
    ] {
        let app = app(&format!("[shop]\nclient_origins = ['{text}']"));
        assert_eq!(app.client_origins, [origin.into()].into());
    }
    for wrong in [
        "hunter2",
        "*",
        "https://*.hunter2.example",
        "https://hunter2.example/shop",
        "https://hunter2.example?a",
        "https://hunter2@shop.example",
        "file:///hunter2",
    ] {
        let problem = app_problem(&format!("client_origins = ['{wrong}']"));
        let expected = "client_origins at position 1 must be an origin such as ";
        assert!(problem.starts_with(expected), "{wrong}: {problem}");
    }
}

/// The table of a provider with every field.
fn full_table(provider: &str) -> &'static str {
    let start = format!("[shop.{provider}]");
    let mut tables = FULL_APPS.split("\n\n");
    tables.find(|table| table.starts_with(&start)).unwrap()
}

/// The problem with the full table of a provider after a change.
fn provider_problem(provider: &str, original: &str, replacement: &str) -> String {
    let table = full_table(provider);
    let changed = table.replacen(original, replacement, 1);
    assert_ne!(changed, table);
    app_problem(&in_folder(&changed, secrets().path()))
}

#[test]
fn explains_problems_with_the_credentials_of_apple() {
    let id = "must be the 10 letters and digits that the Apple developer account shows";
    let sandbox = "sandbox_key_id must be set together with sandbox_key or sandbox_key_file";
    for (original, replacement, expected) in [
        ("TEAM123456", "hunter2", format!("team_id {id}")),
        ("KEY1234567", "hunter2hun", format!("key_id {id}")),
        ("KEY7654321", "", format!("sandbox_key_id {id}")),
        (
            "com.example.shop\"",
            "hunter2/*\"",
            "topic must be a bundle ID such as com.example.shop".into(),
        ),
        (
            "com.example.shop.mac",
            "",
            "macos_topic must be a bundle ID such as com.example.shop".into(),
        ),
        (
            "key_file = \"/run/secrets/apns.p8\"",
            "",
            "key or key_file is required".into(),
        ),
        (
            "key_file = ",
            "key = 'hunter2'\nkey_file = ",
            "key and key_file cannot be used together".into(),
        ),
        (
            "key_file = \"/run/secrets/apns.p8\"",
            "key = 'hunter2'",
            "key must be the whole text of the .p8 file from Apple".into(),
        ),
        (
            "apns.p8",
            "vapid",
            "key must be the whole text of the .p8 file from Apple".into(),
        ),
        (
            "apns-sandbox.p8",
            "vapid",
            "sandbox_key must be the whole text of the .p8 file from Apple".into(),
        ),
        ("sandbox_key_id = \"KEY7654321\"", "", sandbox.into()),
        (
            "sandbox_key_file = \"/run/secrets/apns-sandbox.p8\"",
            "",
            sandbox.into(),
        ),
        (
            "retry_after = 900",
            "retry_after = 9",
            "retry_after must be from 10 to 3600 seconds".into(),
        ),
        (
            "retry_after = 900",
            "retry_after = 3601",
            "retry_after must be from 10 to 3600 seconds".into(),
        ),
    ] {
        let problem = provider_problem("apns", original, replacement);
        assert_eq!(problem, format!("apns.{expected}"));
    }
    let problem = provider_problem("apns", "apns.p8", "hunter2.p8");
    assert!(
        problem.starts_with("apns.key_file cannot be read: "),
        "{problem}"
    );
}

/// A simulated provider has a host of its own, and TLS like the real one.
#[test]
fn a_provider_can_have_another_host() {
    let url = "https://127.0.0.1:8443";
    let [apns, fcm] = ["apns", "fcm"].map(full_table);
    let apps = format!("{apns}\nurl = '{url}'\nsandbox_url = '{url}'\n{fcm}\nurl = '{url}'");
    let app = app(&in_folder(&apps, secrets().path()));
    let apns = app.apns.unwrap();
    let urls = [&apns.url, &apns.sandbox_url, &app.fcm.unwrap().url];
    assert_eq!(urls.map(|url| url.origin().ascii_serialization()), [url; 3]);

    for wrong in [
        "hunter2",
        "http://hunter2",
        "https://hunter2/path",
        "https://hunter2@host",
        "https://hunter{2}",
    ] {
        for (provider, field) in [("apns", "url"), ("apns", "sandbox_url"), ("fcm", "url")] {
            let limit = "max_connections";
            let changed = format!("{field} = '{wrong}'\n{limit}");
            let problem = provider_problem(provider, limit, &changed);
            let expected = "must be a URL such as https://host:port, without a path";
            assert_eq!(problem, format!("{provider}.{field} {expected}"));
        }
    }
}

#[test]
fn explains_problems_with_the_credentials_of_google() {
    let secrets = secrets();
    let file = secrets.path().join("firebase.json");
    let problem = || {
        let fcm = format!(
            "[shop.fcm]\nservice_account_file = '{}'",
            file.to_str().unwrap()
        );
        app_problem(&fcm)
    };
    let expected = "fcm.service_account must be the JSON of a service account key";
    for wrong in [
        "hunter2".to_owned(),
        json!({ "project_info": { "project_id": "hunter2" } }).to_string(),
        service_account(json!({ "client_email": null })),
        service_account(json!({ "project_id": "hunter2/../other" })),
        service_account(json!({ "project_id": "" })),
    ] {
        fs::write(&file, wrong).unwrap();
        assert!(problem().starts_with(expected), "{}", problem());
    }
    for wrong in ["hunter2", &p256_key()] {
        fs::write(&file, service_account(json!({ "private_key": wrong }))).unwrap();
        let expected = "fcm.service_account has a private_key that is not an RSA key";
        assert!(problem().starts_with(expected), "{}", problem());
    }
    let missing = app_problem("[shop.fcm]");
    assert_eq!(
        missing,
        "fcm.service_account or service_account_file is required"
    );
}

/// The first key is the current one. Browsers that subscribed with an older key need that one.
#[test]
fn reads_several_vapid_keys_in_their_order() {
    let secrets = secrets();
    let keys = in_folder(
        r#"[shop.web_push]
        subject = "https://shop.example/contact"
        [[shop.web_push.keys]]
        private_key_file = "/run/secrets/vapid.pem"
        [[shop.web_push.keys]]
        private_key_file = "/run/secrets/vapid"
    "#,
        secrets.path(),
    );
    let web_push = app(&keys).web_push.unwrap();
    let pem = fs::read_to_string(secrets.path().join("vapid.pem")).unwrap();
    let new = crate::crypto::jwt::EcKey::from_pem(&pem).unwrap();
    let old = crate::crypto::jwt::EcKey::from_base64url(VAPID_KEY).unwrap();
    let found: Vec<_> = web_push.keys.iter().map(|key| key.public_key()).collect();
    assert_eq!(found, [new.public_key(), old.public_key()]);
    assert_eq!(web_push.default_link, None);
}

#[test]
fn explains_problems_with_vapid_keys() {
    let subject = "subject must be mailto:name@host or a URL with https";
    for wrong in [
        "hunter2",
        "mailto:hunter2",
        "mailto:@hunter2",
        "mailto: a@hunter2",
        "mailto:<a@hunter2>",
        "http://hunter2.example",
    ] {
        let problem = provider_problem("web_push", "mailto:push@shop.example", wrong);
        assert_eq!(problem, format!("web_push.{subject}"), "{wrong}");
    }
    let file = "private_key_file = \"/run/secrets/vapid\"";
    let several = |keys: &[&str]| {
        let keys = keys
            .iter()
            .map(|key| format!("[[shop.web_push.keys]]\n{key}\n"));
        format!(
            "default_link = 'https://shop.example'\n{}#",
            keys.collect::<String>()
        )
    };
    let key = "private_key must be a P-256 key, as 32 bytes in base64url or in PEM";
    let known = format!("private_key = '{VAPID_KEY}'");
    for (original, replacement, expected) in [
        (
            file,
            String::new(),
            "private_key or private_key_file is required".to_owned(),
        ),
        (file, "private_key = 'hunter2'".to_owned(), key.to_owned()),
        (
            "default_link = ",
            several(&[file]),
            "private_key cannot be used together with keys. Add it to them".to_owned(),
        ),
        (
            "https://shop.example",
            "hunter2".to_owned(),
            "default_link must be a URL such as https://shop.example".to_owned(),
        ),
        (
            "https://shop.example",
            format!("https://shop.example/{}", "x".repeat(980)),
            "default_link must have at most 1000 bytes".to_owned(),
        ),
    ] {
        let problem = provider_problem("web_push", original, &replacement);
        assert_eq!(problem, format!("web_push.{expected}"));
    }
    for (keys, expected) in [
        (
            vec![&*known, "private_key = 'hunter2'"],
            format!("keys at position 2 {key}"),
        ),
        (
            vec![&known, ""],
            "keys at position 2 private_key or private_key_file is required".to_owned(),
        ),
        (
            vec![&known, &known],
            "keys has the same key twice".to_owned(),
        ),
    ] {
        let table = format!(
            "[shop.web_push]\nsubject = 'mailto:a@b.example'\n{}",
            several(&keys)
        );
        assert_eq!(app_problem(&table), format!("web_push.{expected}"));
    }
}

#[test]
fn a_key_may_do_only_what_exists() {
    let expected = "key backend: permissions must list some of messages:send, messages:read, ";
    for wrong in ["[]", "['hunter2']", "['messages:send', 'hunter2']", "['*']"] {
        let api_keys = API_KEYS.replace("[\"messages:send\"]", wrong);
        let problem = problem(&[("API_KEYS", &api_keys)], "API_KEYS");
        assert!(problem.starts_with(expected), "{problem}");
    }
    for (apps, expected) in [
        ("[]", "apps must list at least one app"),
        (
            "['shop', 'hunter2']",
            "apps can only name tables of SOUS_PUSH_APPS, which has shop",
        ),
        (
            "['*']",
            "apps can only name tables of SOUS_PUSH_APPS, which has shop",
        ),
    ] {
        let api_keys = API_KEYS.replace("[\"shop\"]", apps);
        let problem = problem(&[("API_KEYS", &api_keys)], "API_KEYS");
        assert_eq!(problem, format!("key backend: {expected}"));
    }
}

#[test]
fn every_key_has_a_secret_of_its_own() {
    let twice = format!("{API_KEYS}{}", API_KEYS.replace("backend", "worker"));
    let problem = |api_keys: &str| self::problem(&[("API_KEYS", api_keys)], "API_KEYS");
    let expected = "key worker: secret_sha256 is that of another key. Each needs its own";
    assert_eq!(problem(&twice), expected);
    let hash = "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b";
    let problem = problem(&API_KEYS.replace(hash, "hunter2"));
    let expected = "key backend: secret_sha256 must be the 64 hexadecimal digits";
    assert!(problem.starts_with(expected), "{problem}");
}

#[test]
fn a_webhook_gets_the_events_that_it_names() {
    let webhooks = format!(
        "{WEBHOOKS}[quiet]\n{}",
        WEBHOOKS.replace("[main]", "events = ['user.erased']")
    );
    let config = load(&[("WEBHOOKS", &webhooks)]).unwrap();
    let wanted: BTreeMap<_, BTreeSet<_>> = config
        .webhooks
        .iter()
        .map(|webhook| {
            let kinds = EventKind::ALL.iter().copied();
            (
                &*webhook.name,
                kinds.filter(|kind| webhook.events.wants(*kind)).collect(),
            )
        })
        .collect();
    assert_eq!(wanted["quiet"], [EventKind::UserErased].into());
    assert_eq!(wanted["main"].len(), EventKind::ALL.len() - 2);
    assert!(!wanted["main"].contains(&EventKind::MessageAccepted));
    assert!(!wanted["main"].contains(&EventKind::MessageOpened));
}

#[test]
fn explains_problems_with_webhooks() {
    let secrets = "secrets must be whsec_ followed by 24 to 64 bytes in base64, several with spaces \
                   between them";
    let secret = testing::WEBHOOK_SECRET;
    for (original, replacement, expected) in [
        ("secrets = ", "# ", secrets),
        (secret, "hunter2", secrets),
        (secret, "whsec_aHVudGVyMg==", secrets),
        (secret, &format!("{secret} hunter2"), secrets),
        (
            "https://",
            "ftp://",
            "url must be a URL such as https://host/path",
        ),
        (
            "https://hunter2.example/push-events",
            "hunter2",
            "url must be a URL such as https://host/path",
        ),
    ] {
        let webhooks = WEBHOOKS.replace(original, replacement);
        let problem = problem(&[("WEBHOOKS", &webhooks)], "WEBHOOKS");
        assert_eq!(problem, format!("webhook main: {expected}"));
    }
    for events in [
        "[]",
        "['hunter2']",
        "['order.*']",
        "['message.failed', 'hunter2']",
        "['*']",
    ] {
        let webhooks = format!("{WEBHOOKS}events = {events}");
        let problem = problem(&[("WEBHOOKS", &webhooks)], "WEBHOOKS");
        assert!(
            problem.starts_with("webhook main: events must list some of message."),
            "{problem}"
        );
    }
}

#[test]
fn sends_secrets_without_tls_only_into_an_allowed_network() {
    let webhooks = WEBHOOKS.replace("https://hunter2.example", "http://Backend:3000");
    let allowed = ("ALLOWED_PRIVATE_ADDRESSES", "backend tokens.internal");
    assert!(load(&[("WEBHOOKS", &webhooks), allowed]).is_ok());
    let expected = "must use https, or name a host of SOUS_PUSH_ALLOWED_PRIVATE_ADDRESSES";
    let problem = problem(&[("WEBHOOKS", &webhooks)], "WEBHOOKS");
    assert_eq!(problem, format!("webhook main: url {expected}"));

    let secrets = secrets();
    let fcm = "[shop.fcm]\nservice_account_file = \"/run/secrets/firebase.json\"\n\
               token_url = 'http://tokens.internal/token'";
    let fcm = in_folder(fcm, secrets.path());
    let config = load(&[("APPS", &fcm), allowed]).unwrap();
    let token_url = &config.apps[APP].fcm.as_ref().unwrap().token_url;
    assert_eq!(token_url.as_str(), "http://tokens.internal/token");
    let problem = self::problem(&[("APPS", &fcm)], "APPS");
    assert_eq!(problem, format!("app shop: fcm.token_url {expected}"));
}

#[test]
fn an_address_without_tls_is_in_an_allowed_network() {
    let allowed = ("ALLOWED_PRIVATE_ADDRESSES", "10.1.0.0/16 fd00::/8");
    let load = |host: &str| {
        let webhooks = WEBHOOKS.replace("https://hunter2.example", &format!("http://{host}"));
        load(&[("WEBHOOKS", &webhooks), allowed])
    };
    for host in ["10.1.2.3:3000", "[fd00::1]:3000"] {
        assert!(load(host).is_ok(), "{host}");
    }
    for host in ["10.2.0.1", "127.0.0.1", "8.8.8.8", "[2606:4700::1]"] {
        assert!(load(host).is_err(), "{host}");
    }
}
