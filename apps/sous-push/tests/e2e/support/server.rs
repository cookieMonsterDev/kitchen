use std::{
    collections::BTreeMap,
    fmt::Display,
    fs::{self, File},
    io::Write,
    net::{TcpListener, UdpSocket},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{
        LazyLock,
        atomic::{AtomicU16, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use aws_lc_rs::digest::{SHA256, digest};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::sleep;

use super::{
    Api, CLIENT_SECRET, CONTENT_MARKER, Database, PATIENCE, Providers, USER_MARKER,
    WebhookReceiver, devices::TOKEN_MARKER, host, image, is_image_tested,
    providers::OptionalProviderUrls, webhook_receiver::secret_marker,
};

/// The API key that each server knows. It may do everything with the app `shop`.
const DEFAULT_API_KEY: &str = "backend";

const API_KEY_SECRET_PREFIX: &str = "e2e-api-key-secret-of-";

const PERMISSIONS: [&str; 12] = [
    "messages:send",
    "messages:read",
    "users:read",
    "users:write",
    "users:erase",
    "events:read",
    "events:write",
    "providers:read",
    "campaigns:write",
    "campaigns:read",
    "content:write",
    "content:read",
];

/// Optional per-app features matching `Feature::ALL` in the server configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Feature {
    Templates,
    QuietHours,
    Limits,
    Grouping,
    LiveActivities,
    OnlyWhenNeeded,
    ClearEverywhere,
    Fallback,
    Tracking,
    Encryption,
    UnifiedPush,
    Kaios,
    Direct,
    Hms,
    Harmonyos,
    UbuntuTouch,
    Wns,
}

impl Feature {
    pub const ALL: &[Self] = &[
        Self::Templates,
        Self::QuietHours,
        Self::Limits,
        Self::Grouping,
        Self::LiveActivities,
        Self::OnlyWhenNeeded,
        Self::ClearEverywhere,
        Self::Fallback,
        Self::Tracking,
        Self::Encryption,
        Self::UnifiedPush,
        Self::Kaios,
        Self::Direct,
        Self::Hms,
        Self::Harmonyos,
        Self::UbuntuTouch,
        Self::Wns,
    ];

    /// The TOML setting name under `[<app>.<setting>]`.
    pub const fn setting(self) -> &'static str {
        match self {
            Self::Templates => "templates",
            Self::QuietHours => "quiet_hours",
            Self::Limits => "limits",
            Self::Grouping => "grouping",
            Self::LiveActivities => "live_activities",
            Self::OnlyWhenNeeded => "only_when_needed",
            Self::ClearEverywhere => "clear_everywhere",
            Self::Fallback => "fallback",
            Self::Tracking => "tracking",
            Self::Encryption => "encryption",
            Self::UnifiedPush => "unified_push",
            Self::Kaios => "kaios",
            Self::Direct => "direct",
            Self::Hms => "hms",
            Self::Harmonyos => "harmonyos",
            Self::UbuntuTouch => "ubuntu_touch",
            Self::Wns => "wns",
        }
    }
}

/// Of the PostgreSQL server in `compose.test.yaml`.
const DATABASE_PASSWORD: &str = "test-database-password";

/// Time for Docker to start a container, which can take long while other tests use all CPUs.
const CONTAINER_START_TIMEOUT: Duration = Duration::from_secs(120);

/// Longer than the default time to shut down, with the time to give work back.
const STOP_TIMEOUT: Duration = Duration::from_secs(50);

/// How long to wait for a server that has just been started.
fn start_patience() -> Duration {
    if is_image_tested() {
        CONTAINER_START_TIMEOUT + PATIENCE
    } else {
        PATIENCE
    }
}

/// The configuration of an app: values by table and name. The empty table is the app itself.
#[derive(Clone, Default)]
pub struct App(BTreeMap<String, BTreeMap<String, Value>>);

impl App {
    /// Ensures a sub-table exists even when it has no keys (such as `[shop.fallback]`).
    pub fn table(mut self, table: &str) -> Self {
        self.0.entry(table.to_owned()).or_default();
        self
    }

    /// The value is written in TOML.
    pub fn set(mut self, table: &str, name: &str, value: impl Into<Value>) -> Self {
        let table = self.0.entry(table.to_owned()).or_default();
        table.insert(name.to_owned(), value.into());
        self
    }

    pub fn get(&self, table: &str, name: &str) -> Value {
        self.0[table][name].clone()
    }

    pub fn without(mut self, table: &str) -> Self {
        self.0.remove(table);
        self
    }

    fn to_toml(&self, app: &str) -> String {
        let tables = self.0.iter().map(|(table, values)| {
            let table = match table.as_str() {
                "" => format!("[{app}]\n"),
                table => format!("[{app}.{table}]\n"),
            };
            let values = values
                .iter()
                .map(|(name, value)| format!("{name} = {}\n", in_toml(value)));
            table + &values.collect::<String>()
        });
        tables.collect()
    }
}

/// Only objects differ from JSON.
fn in_toml(value: &Value) -> String {
    match value {
        Value::Array(values) => {
            let values: Vec<_> = values.iter().map(in_toml).collect();
            format!("[{}]", values.join(", "))
        }
        Value::Object(fields) => {
            let fields = fields.iter();
            let fields: Vec<_> = fields
                .map(|(name, value)| format!("{name} = {}", in_toml(value)))
                .collect();
            format!("{{ {} }}", fields.join(", "))
        }
        value => value.to_string(),
    }
}

/// A configuration in which everything but the changes of a test is usual.
#[derive(Clone)]
pub struct ServerConfig {
    volume: Option<String>,
    variables: BTreeMap<String, String>,
    apps: BTreeMap<String, App>,
    api_keys: BTreeMap<String, String>,
    webhooks: BTreeMap<String, String>,
    /// Names of real push services that lead to this machine. Only for a tested image.
    names: Vec<&'static str>,
    ca_pem: Option<String>,
    optional_providers: OptionalProviderUrls,
}

impl ServerConfig {
    pub fn new(database: &Database, providers: &Providers, receiver: &WebhookReceiver) -> Self {
        let (variable, value) = database.variable();
        let app = providers
            .app()
            .set("", "webhook", "main")
            .set("", "client_secrets", json!([CLIENT_SECRET]))
            .set("", "client_origins", json!(["https://shop.example"]));
        Self {
            volume: database.volume().map(str::to_owned),
            variables: BTreeMap::new(),
            apps: BTreeMap::new(),
            api_keys: BTreeMap::new(),
            webhooks: BTreeMap::new(),
            names: Vec::new(),
            ca_pem: Some(providers.ca_pem().to_owned()),
            optional_providers: providers.optional_urls(),
        }
        .set(variable, value)
        // The most detailed level, because the output is searched for secrets.
        .set("LOG", "trace")
        .set("ALLOWED_PRIVATE_ADDRESSES", host())
        .app("shop", app)
        .api_key(DEFAULT_API_KEY, &["shop"], &PERMISSIONS, "")
        .webhook("main", receiver, &[])
    }

    /// Sets the variable `SOUS_PUSH_<name>`.
    pub fn set(self, name: &str, value: impl Display) -> Self {
        self.set_standard(&format!("SOUS_PUSH_{name}"), value)
    }

    /// Sets a variable that is not only for sous-push.
    pub fn set_standard(mut self, name: &str, value: impl Display) -> Self {
        self.variables.insert(name.to_owned(), value.to_string());
        self
    }

    /// Adds or replaces an app.
    pub fn app(mut self, name: &str, app: App) -> Self {
        self.apps.insert(name.to_owned(), app);
        self
    }

    /// Changes the app `shop`.
    pub fn shop(mut self, change: impl FnOnce(App) -> App) -> Self {
        let app = self.apps.remove("shop").unwrap();
        self.app("shop", change(app))
    }

    /// Enables an optional feature or optional provider on the `shop` app, wiring simulator URLs
    /// and credentials automatically for optional providers.
    pub fn turn_on(self, feature: Feature) -> Self {
        let urls = self.optional_providers.clone();
        self.shop(|app| match feature {
            Feature::Templates => app.set("templates", "fallback_language", "en"),
            Feature::QuietHours => {
                app.set("quiet_hours", "from", "22:00")
                    .set("quiet_hours", "to", "07:00")
            }
            Feature::Limits => app.set(
                "",
                "limits",
                json!([{ "name": "all", "messages": 100, "per": "hour" }]),
            ),
            Feature::Grouping => app.set("grouping", "window", 30).set(
                "grouping",
                "text",
                json!({ "en": "{{ count }} new messages" }),
            ),
            Feature::LiveActivities => app.table("live_activities"),
            Feature::OnlyWhenNeeded => {
                app.set("only_when_needed", "wait", 2)
                    .set("only_when_needed", "online_for", 60)
            }
            Feature::ClearEverywhere => app.set("clear_everywhere", "silent_updates", true),
            Feature::Fallback => app.table("fallback"),
            Feature::Tracking => app.set("tracking", "key", "e2e-tracking-key-0123456789abcdef"),
            Feature::Encryption => {
                app.set("encryption", "neutral_text", json!({ "en": "New message" }))
            }
            Feature::UnifiedPush => app.set("unified_push", "confirm", false),
            Feature::Kaios => app.table("kaios"),
            Feature::Direct => app.set("direct", "ping", 30),
            Feature::Hms => urls.apply_hms(app),
            Feature::Harmonyos => urls.apply_harmonyos(app),
            Feature::UbuntuTouch => urls.apply_ubuntu_touch(app),
            Feature::Wns => urls.apply_wns(app),
        })
    }

    /// Adds or replaces an API key. `options` are further lines of TOML.
    pub fn api_key(
        mut self,
        name: &str,
        apps: &[&str],
        permissions: &[&str],
        options: &str,
    ) -> Self {
        let secret_sha256 = hex::encode(digest(&SHA256, api_key_secret(name).as_bytes()));
        let entry = format!(
            "secret_sha256 = \"{secret_sha256}\"\napps = {apps:?}\npermissions = {permissions:?}\n{options}\n"
        );
        self.api_keys.insert(name.to_owned(), entry);
        self
    }

    /// Limits what the usual API key may do.
    pub fn limit_api_key(self, options: &str) -> Self {
        self.api_key(DEFAULT_API_KEY, &["shop"], &PERMISSIONS, options)
    }

    /// Adds or replaces a webhook. Without `events` it gets the usual ones.
    pub fn webhook(mut self, name: &str, receiver: &WebhookReceiver, events: &[&str]) -> Self {
        let (url, secret) = (receiver.url(), &receiver.secret);
        let events = match events {
            [] => String::new(),
            events => format!("events = {events:?}\n"),
        };
        let entry = format!("url = \"{url}\"\nsecrets = \"{secret}\"\n{events}");
        self.webhooks.insert(name.to_owned(), entry);
        self
    }

    /// Lets this name of a real push service lead to this machine.
    pub fn redirect(mut self, name: &'static str) -> Self {
        assert!(is_image_tested(), "only a container has its own names");
        self.names.push(name);
        let allowed = [&[host()], &self.names[..]].concat().join(" ");
        self.set("ALLOWED_PRIVATE_ADDRESSES", allowed)
    }

    /// Runs the server until it exits, which it is expected to do soon.
    pub fn run_to_exit(self) -> Output {
        self.spawn().expect_exit(start_patience())
    }

    /// Runs the server without waiting until it is ready.
    pub fn spawn(self) -> Server {
        let apps = self.apps.iter().map(|(name, app)| app.to_toml(name));
        let apps: String = apps.collect();
        let (api_keys, webhooks) = (toml(&self.api_keys), toml(&self.webhooks));
        let config = self
            .set("APPS", apps)
            .set("API_KEYS", api_keys)
            .set("WEBHOOKS", webhooks);
        Server::spawn(&config)
    }

    pub async fn start(self) -> Server {
        let mut server = self.spawn();
        server.wait_until_ready().await;
        server
    }
}

/// What a test does to a server from outside.
#[derive(Clone, Copy)]
pub enum Signal {
    Pause,
    Continue,
    Terminate,
}

/// A running server. When it ends, its output is searched for secrets.
pub struct Server {
    process: Child,
    pub url: String,
    container: String,
    output: TempDir,
    is_stopped: bool,
}

impl Server {
    fn spawn(config: &ServerConfig) -> Self {
        let port = free_port();
        let output = tempfile::tempdir().unwrap();
        let mut config = config.clone();
        if let Some(ca_pem) = &config.ca_pem {
            let file = output.path().join("ca.pem");
            fs::write(&file, ca_pem).unwrap();
            let file = match is_image_tested() {
                true => "/ca.pem",
                false => file.to_str().unwrap(),
            };
            config = config.set("EXTRA_CA_FILE", file);
        }
        let process = command(port, &config, &output)
            .stdout(File::create(output.path().join("stdout")).unwrap())
            .stderr(File::create(output.path().join("stderr")).unwrap())
            .spawn()
            .unwrap();
        Self {
            process,
            url: format!("http://127.0.0.1:{port}"),
            container: container_name(port),
            output,
            is_stopped: false,
        }
    }

    /// Process ID of the server when running the local binary (not a container).
    pub fn pid(&self) -> Option<u32> {
        (!is_image_tested()).then(|| self.process.id())
    }

    /// A client with the API key that may do everything.
    pub fn api(&self) -> Api {
        self.api_of(DEFAULT_API_KEY)
    }

    /// A client with the API key of this name.
    pub fn api_of(&self, api_key: &str) -> Api {
        Api::new(&self.url, &api_key_secret(api_key))
    }

    /// A client with this secret or token, or without one when it is empty.
    pub fn api_with(&self, secret: &str) -> Api {
        Api::new(&self.url, secret)
    }

    /// The status of a `GET` without an API key, or `None` when nothing answers.
    pub async fn status(&self, path: &str) -> Option<u16> {
        let response = reqwest::get(format!("{}{path}", self.url)).await.ok()?;
        Some(response.status().as_u16())
    }

    /// Runs the health probe of the container against this server.
    pub fn healthcheck(&self) -> ExitStatus {
        if is_image_tested() {
            let mut command = Command::new("docker");
            let probe = ["exec", &self.container, "sous-push", "healthcheck"];
            return command.args(probe).status().unwrap();
        }
        let address = self.url.trim_start_matches("http://");
        Command::new(env!("CARGO_BIN_EXE_sous-push"))
            .arg("healthcheck")
            .env_clear()
            .env("SOUS_PUSH_LISTEN_ADDR", address)
            .status()
            .unwrap()
    }

    /// Runs `sous-push import` for the app `shop` of this server, with the file as its input.
    pub fn import(&self, options: &[&str], file: &str) -> Output {
        let api_key = api_key_secret(DEFAULT_API_KEY);
        let mut command = if is_image_tested() {
            let mut command = Command::new("docker");
            command
                .args(["exec", "--interactive", "--env", "SOUS_PUSH_API_KEY"])
                .args([&self.container, "sous-push"]);
            command
        } else {
            let mut command = Command::new(env!("CARGO_BIN_EXE_sous-push"));
            command.env_clear();
            command
        };
        // On macOS, the port is another one inside of the container.
        let url = match is_image_tested() && cfg!(target_os = "macos") {
            true => "http://127.0.0.1:8080",
            false => &self.url,
        };
        let mut import = command
            .args(["import", "-", "--app", "shop", "--url", url])
            .args(options)
            .env("SOUS_PUSH_API_KEY", api_key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // It can stop before it has read everything.
        let _ = import.stdin.take().unwrap().write_all(file.as_bytes());
        let output = import.wait_with_output().unwrap();
        for text in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(text).to_lowercase();
            for secret in [TOKEN_MARKER, USER_MARKER, API_KEY_SECRET_PREFIX] {
                assert!(!text.contains(secret), "leaked by the import: {text}");
            }
        }
        output
    }

    /// Ends the server at once, like a crash.
    pub fn kill(mut self) {
        self.is_stopped = true;
        self.end();
    }

    /// Sends `SIGTERM`, expects a successful exit and returns the time it took.
    pub fn stop(mut self) -> Duration {
        self.terminate()
    }

    pub fn signal(&self, signal: Signal) {
        let mut command = if is_image_tested() {
            let action: &[_] = match signal {
                Signal::Pause => &["pause"],
                Signal::Continue => &["unpause"],
                Signal::Terminate => &["kill", "--signal", "TERM"],
            };
            let mut command = Command::new("docker");
            command.args(action).arg(&self.container);
            command
        } else {
            let name = match signal {
                Signal::Pause => "-STOP",
                Signal::Continue => "-CONT",
                Signal::Terminate => "-TERM",
            };
            let mut command = Command::new("kill");
            command.args([name, &self.process.id().to_string()]);
            command
        };
        let status = command.stdout(Stdio::null()).status();
        assert!(status.unwrap().success());
    }

    fn terminate(&mut self) -> Duration {
        self.is_stopped = true;
        let started_at = Instant::now();
        // `docker run` passes it on.
        let sent = Command::new("kill")
            .args(["-TERM", &self.process.id().to_string()])
            .status();
        assert!(sent.unwrap().success());
        let status = self.wait_for_exit(STOP_TIMEOUT, "the server ignored SIGTERM");
        let duration = started_at.elapsed();
        assert!(status.success(), "{status}:\n{}", self.output());
        self.check_output();
        duration
    }

    /// Expects the server to exit by itself.
    fn expect_exit(mut self, patience: Duration) -> Output {
        self.is_stopped = true;
        let status = self.wait_for_exit(patience, "the server did not exit");
        let read = |name| fs::read(self.output.path().join(name)).unwrap();
        Output {
            status,
            stdout: read("stdout"),
            stderr: read("stderr"),
        }
    }

    /// Ends a server that still runs after this time, and panics with the problem and its output.
    fn wait_for_exit(&mut self, patience: Duration, problem: &str) -> ExitStatus {
        let deadline = Instant::now() + patience;
        while Instant::now() < deadline {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.end();
        panic!("{problem}:\n{}", self.output());
    }

    pub async fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + start_patience();
        while self.status("/health/ready").await != Some(200) {
            if let Some(status) = self.process.try_wait().unwrap() {
                self.is_stopped = true;
                panic!("the server did not start, {status}:\n{}", self.output());
            }
            assert!(Instant::now() < deadline, "the server did not become ready");
            sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn output(&self) -> String {
        ["stdout", "stderr"]
            .map(|name| fs::read_to_string(self.output.path().join(name)).unwrap())
            .concat()
    }

    fn check_output(&self) {
        let stdout = fs::read_to_string(self.output.path().join("stdout")).unwrap();
        for line in stdout.lines() {
            let entry = serde_json::from_str::<Value>(line);
            assert!(entry.is_ok(), "not a JSON log line: {line}");
        }

        let forbidden = [
            API_KEY_SECRET_PREFIX,
            CLIENT_SECRET,
            CONTENT_MARKER,
            USER_MARKER,
            TOKEN_MARKER,
            &secret_marker(),
            DATABASE_PASSWORD,
            // Endpoints of browsers, tokens that are signed, and access tokens of Google.
            "/device-",
            "eyJ",
            "ya29.",
            "BEGIN PRIVATE KEY",
        ]
        .map(str::to_lowercase);
        for line in self.output().to_lowercase().lines() {
            let leak = forbidden.iter().find(|text| line.contains(*text));
            assert_eq!(leak, None, "leaked by the server: {line}");
        }
    }

    fn end(&mut self) {
        if is_image_tested() {
            // Killing `docker run` would leave the container behind.
            let _ = Command::new("docker")
                .args(["rm", "--force", "--volumes", &self.container])
                .stdout(Stdio::null())
                .status();
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.is_stopped {
            return;
        }
        if thread::panicking() {
            self.end();
            eprintln!("output of the server {}:\n{}", self.url, self.output());
        } else {
            self.terminate();
        }
    }
}

/// Runs the server with exactly these variables, named without `SOUS_PUSH_`, until it exits, which it
/// is expected to do soon.
pub fn run_to_exit(variables: &[(&str, &str)]) -> Output {
    let mut config = ServerConfig {
        volume: None,
        variables: BTreeMap::new(),
        apps: BTreeMap::new(),
        api_keys: BTreeMap::new(),
        webhooks: BTreeMap::new(),
        names: Vec::new(),
        ca_pem: None,
        optional_providers: OptionalProviderUrls::default(),
    };
    for (name, value) in variables {
        config = config.set(name, value);
    }
    Server::spawn(&config).expect_exit(start_patience())
}

fn command(port: u16, config: &ServerConfig, files: &TempDir) -> Command {
    let own_address = format!("127.0.0.1:{port}");
    let Some(image) = image() else {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sous-push"));
        command
            .env_clear()
            .env("SOUS_PUSH_LISTEN_ADDR", own_address)
            .envs(&config.variables);
        return command;
    };
    // An attached `docker run` forwards signals and returns the exit code of the server.
    let mut command = Command::new("docker");
    command
        .args(["run", "--rm", "--label", "sous-push=1"])
        .args(["--name", &container_name(port)]);
    if config.ca_pem.is_some() {
        let directory = files.path().display();
        command.arg(format!("--volume={directory}/ca.pem:/ca.pem:ro"));
    }
    let gateway = if cfg!(target_os = "macos") {
        command.arg(format!("--publish={own_address}:8080"));
        "host-gateway"
    } else {
        // Only with the network of the host can it reach what listens for the machine itself.
        command.args(["--network", "host"]);
        command.args(["--env", &format!("SOUS_PUSH_LISTEN_ADDR={own_address}")]);
        "127.0.0.1"
    };
    for name in [&["host.docker.internal"], &config.names[..]].concat() {
        command.arg(format!("--add-host={name}:{gateway}"));
    }
    if let Some(volume) = &config.volume {
        command.arg(format!("--volume={volume}:/data"));
    }
    for (name, value) in &config.variables {
        command.args(["--env", name]).env(name, value);
    }
    command.arg(image);
    command
}

/// Has the process ID, because an interrupted run can leave a container that holds no port.
fn container_name(port: u16) -> String {
    format!("sous-push-e2e-{}-{port}", std::process::id())
}

fn api_key_secret(name: &str) -> String {
    format!("{API_KEY_SECRET_PREFIX}{name}")
}

fn toml(tables: &BTreeMap<String, String>) -> String {
    let tables = tables
        .iter()
        .map(|(name, entries)| format!("[{name}]\n{entries}"));
    tables.collect()
}

/// A port that no other test gets, also when several runs share the machine. Ports that the system
/// assigns to receivers and outgoing connections start above all of these.
fn free_port() -> u16 {
    const COUNT: u16 = 1_000;
    /// Claims a range for this process until it ends, by its first port. The claim is for UDP, so that
    /// a server can still use the port.
    static RANGE: LazyLock<UdpSocket> = LazyLock::new(|| {
        (10_000..30_000)
            .step_by(COUNT.into())
            .find_map(|first| UdpSocket::bind(("127.0.0.1", first)).ok())
            .expect("other test runs have all the ports")
    });
    static USED: AtomicU16 = AtomicU16::new(0);
    let first = RANGE.local_addr().unwrap().port();
    loop {
        let port = first + USED.fetch_add(1, Ordering::Relaxed) % COUNT;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}
