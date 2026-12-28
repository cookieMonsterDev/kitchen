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

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::time::sleep;

use super::{
    AZURITE, Bucket, Client, Database, GARAGE, Gate, METADATA_MARKER, PATIENCE, SEAWEEDFS,
    WebhookReceiver, webhook_secret_marker,
};

/// The network that `compose.test.yaml` creates. Its services are reachable there by name.
const DOCKER_NETWORK: &str = "sous-files-test_default";

/// The API key that every server knows. It may use every bucket.
const DEFAULT_API_KEY: &str = "web";

const API_KEY_SECRET_PREFIX: &str = "e2e-api-key-secret-of-";

/// Of the PostgreSQL server in `compose.test.yaml`.
const DATABASE_PASSWORD: &str = "test-database-password";

/// The token of every bucket event in the tests.
pub const EVENT_TOKEN: &str = "e2e-event-token";

/// Time for Docker to start a container, which can take long while other tests use all CPUs.
const CONTAINER_START_TIMEOUT: Duration = Duration::from_secs(120);

/// Longer than the default shutdown timeout with the time to hand work back.
const STOP_TIMEOUT: Duration = Duration::from_secs(50);

pub fn is_image_tested() -> bool {
    image().is_some()
}

fn image() -> Option<String> {
    std::env::var("TEST_IMAGE").ok()
}

/// How long to wait for a server that has just been started.
fn start_patience() -> Duration {
    if is_image_tested() {
        CONTAINER_START_TIMEOUT + PATIENCE
    } else {
        PATIENCE
    }
}

/// A configuration in which everything but the changes of a test is usual.
#[derive(Clone)]
pub struct ServerConfig {
    volume: Option<String>,
    variables: BTreeMap<String, String>,
    /// TOML tables by name, like `api_keys`.
    buckets: BTreeMap<String, String>,
    api_keys: BTreeMap<String, String>,
    webhooks: BTreeMap<String, String>,
}

impl ServerConfig {
    pub fn new(database: &Database, receiver: &WebhookReceiver) -> Self {
        let config = Self {
            volume: database.volume().map(str::to_owned),
            variables: BTreeMap::new(),
            buckets: BTreeMap::new(),
            api_keys: BTreeMap::new(),
            webhooks: BTreeMap::new(),
        };
        let (variable, value) = database.variable();
        config
            .set(variable, value)
            // The most detailed level, because the output is searched for secrets.
            .set("LOG", "trace")
            .set("WEBHOOK_URL", &receiver.url)
            .set("WEBHOOK_SECRETS", &receiver.secret)
            .bucket(SEAWEEDFS.alias, &SEAWEEDFS, "")
            .bucket(GARAGE.alias, &GARAGE, "")
            .bucket(AZURITE.alias, &AZURITE, "")
            .api_key(
                DEFAULT_API_KEY,
                &[SEAWEEDFS.alias, GARAGE.alias, AZURITE.alias],
                "requests_per_second = 1000",
            )
    }

    /// Sets the variable `SOUS_FILES_<name>`.
    pub fn set(self, name: &str, value: impl Display) -> Self {
        self.set_standard(&format!("SOUS_FILES_{name}"), value)
    }

    /// Sets a variable that is not only for sous-files.
    pub fn set_standard(mut self, name: &str, value: impl Display) -> Self {
        self.variables.insert(name.to_owned(), value.to_string());
        self
    }

    /// Adds or replaces the bucket with this alias. `options` are further lines of TOML.
    pub fn bucket(mut self, alias: &str, bucket: &Bucket, options: &str) -> Self {
        self.buckets
            .insert(alias.to_owned(), bucket.config(options));
        self
    }

    /// Lets the server reach this bucket only through the gate. Clients still go straight to it.
    pub fn bucket_behind(mut self, gate: &Gate, bucket: &Bucket) -> Self {
        self.buckets
            .insert(bucket.alias.to_owned(), bucket.config_at(&gate.url, ""));
        self
    }

    /// Adds or replaces the API key with this name. `options` are further lines of TOML.
    pub fn api_key(mut self, name: &str, buckets: &[&str], options: &str) -> Self {
        let secret_sha256 = hex::encode(Sha256::digest(api_key_secret(name)));
        let entry =
            format!("secret_sha256 = \"{secret_sha256}\"\nbuckets = {buckets:?}\n{options}\n");
        self.api_keys.insert(name.to_owned(), entry);
        self
    }

    /// Adds a webhook with this name, for the option `webhook` of an API key.
    pub fn webhook(mut self, name: &str, receiver: &WebhookReceiver) -> Self {
        let WebhookReceiver { url, secret, .. } = receiver;
        let entry = format!("url = \"{url}\"\nsecrets = [\"{secret}\"]\n");
        self.webhooks.insert(name.to_owned(), entry);
        self
    }

    /// Runs the server until it exits, which it is expected to do soon.
    pub fn run_to_exit(self) -> Output {
        self.spawn().expect_exit(start_patience())
    }

    /// Runs the server without waiting until it is ready.
    pub fn spawn(self) -> Server {
        let (buckets, api_keys) = (toml(&self.buckets), toml(&self.api_keys));
        let webhooks = toml(&self.webhooks);
        let config = self
            .set("BUCKETS", buckets)
            .set("API_KEYS", api_keys)
            .set("WEBHOOKS", webhooks);
        Server::spawn(config.volume.as_deref(), &config.variables)
    }

    pub async fn start(self) -> Server {
        let mut server = self.spawn();
        server.wait_until_ready().await;
        server
    }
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
    pub async fn start(database: &Database, receiver: &WebhookReceiver) -> Self {
        ServerConfig::new(database, receiver).start().await
    }

    fn spawn(volume: Option<&str>, variables: &BTreeMap<String, String>) -> Self {
        let port = free_port();
        let output = tempfile::tempdir().unwrap();
        let process = server_command(port, volume, variables)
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

    /// A client with the API key that may use every bucket.
    pub fn client(&self) -> Client {
        self.client_of(DEFAULT_API_KEY)
    }

    /// A client with the API key of this name.
    pub fn client_of(&self, api_key: &str) -> Client {
        Client::new(&self.url, &api_key_secret(api_key))
    }

    /// The status of a `GET` without an API key, or `None` when nothing answers.
    pub async fn status(&self, path: &str) -> Option<u16> {
        let response = reqwest::get(format!("{}{path}", self.url)).await.ok()?;
        Some(response.status().as_u16())
    }

    /// Runs the health probe of the container against this server.
    pub fn healthcheck(&self) -> ExitStatus {
        if is_image_tested() {
            return self.run_in_container(&["sous-files", "healthcheck"]).status;
        }
        let address_file = self.output.path().join("listen-addr");
        fs::write(&address_file, self.url.trim_start_matches("http://")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_sous-files"))
            .arg("healthcheck")
            .env_clear()
            .env("SOUS_FILES_LISTEN_ADDR_FILE", address_file)
            .status()
            .unwrap()
    }

    /// Runs a program next to the server, as the same user. Only for a tested image.
    pub fn run_in_container(&self, command: &[&str]) -> Output {
        Command::new("docker")
            .args(["exec", &self.container])
            .args(command)
            .output()
            .unwrap()
    }

    /// Gives a program next to the server this input, and returns its output.
    pub fn pipe_through(&self, command: &[&str], input: &[u8]) -> Vec<u8> {
        let mut process = Command::new("docker")
            .args(["exec", "--interactive", &self.container])
            .args(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Dropping the pipe ends the input.
        let sent = process.stdin.take().unwrap().write_all(input);
        let output = process.wait_with_output().unwrap();
        assert!(sent.is_ok() && output.status.success(), "{command:?}");
        output.stdout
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

    fn terminate(&mut self) -> Duration {
        self.is_stopped = true;
        let started_at = Instant::now();
        send_sigterm(&self.process);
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

    /// Waits until a server that has just been started has written this to its log.
    pub async fn wait_until_logged(&self, text: &str) {
        let deadline = Instant::now() + start_patience();
        while !self.output().contains(text) {
            assert!(Instant::now() < deadline, "the server did not log: {text}");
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
            EVENT_TOKEN,
            METADATA_MARKER,
            SEAWEEDFS.secret_access_key,
            GARAGE.secret_access_key,
            AZURITE.secret_access_key,
            &webhook_secret_marker(),
            DATABASE_PASSWORD,
            "X-Amz-Signature",
            "&sig=",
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
                .args(["rm", "--force", &self.container])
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

/// Runs the server with exactly these variables, named without `SOUS_FILES_`, until it exits,
/// which it is expected to do soon.
pub fn run_to_exit(variables: &[(&str, &str)]) -> Output {
    let variables = variables
        .iter()
        .map(|(name, value)| (format!("SOUS_FILES_{name}"), (*value).to_owned()))
        .collect();
    Server::spawn(None, &variables).expect_exit(start_patience())
}

fn server_command(
    port: u16,
    volume: Option<&str>,
    variables: &BTreeMap<String, String>,
) -> Command {
    let Some(image) = image() else {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sous-files"));
        command
            .env_clear()
            .env("SOUS_FILES_LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .envs(variables);
        return command;
    };
    // An attached `docker run` forwards signals and returns the exit code of the server.
    let mut command = Command::new("docker");
    command
        .args(["run", "--rm", "--name", &container_name(port)])
        .args(["--network", DOCKER_NETWORK])
        .arg(format!("--publish=127.0.0.1:{port}:8080"))
        .arg("--add-host=host.docker.internal:host-gateway");
    if let Some(volume) = volume {
        command.arg(format!("--volume={volume}:/data"));
    }
    for (name, value) in variables {
        command.args(["--env", name]).env(name, value);
    }
    command.arg(image);
    command
}

/// Has the process ID, because an interrupted run can leave a container that holds no port.
fn container_name(port: u16) -> String {
    format!("sous-files-e2e-{}-{port}", std::process::id())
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

/// A port that no other test of sous-files gets, also when several runs share the machine. Ports
/// that the system assigns to receivers and outgoing connections start above all of these.
fn free_port() -> u16 {
    const COUNT: u16 = 1_000;
    /// Claims a range for this process until it ends, by its first port. The claim is for UDP, so
    /// that a server can still use the port.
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

fn send_sigterm(process: &Child) {
    let sent = Command::new("kill")
        .args(["-TERM", &process.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn ends_a_server_that_does_not_exit() {
    let (database, receiver) = (Database::new(), WebhookReceiver::start().await);
    let mut server = ServerConfig::new(&database, &receiver).spawn();
    server.wait_until_ready().await;
    let url = server.url.clone();

    let waiting = thread::spawn(|| server.expect_exit(Duration::from_millis(100)));
    let panic = waiting.join().unwrap_err();
    let message = panic.downcast_ref::<String>().unwrap();
    assert!(
        message.starts_with("the server did not exit:\n{"),
        "{message}"
    );
    assert!(reqwest::get(url).await.is_err());
}
