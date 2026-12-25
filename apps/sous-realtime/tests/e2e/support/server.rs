use std::{
    collections::BTreeMap,
    fmt::Display,
    fs::{self, File},
    net::TcpListener,
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU16, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::time::sleep;

use super::{CONTENT_MARKER, PATIENCE, TOKEN_SECRET};

pub const API_KEY: &str = "e2e-api-key-secret";

/// Longer than the default shutdown timeout.
const STOP_TIMEOUT: Duration = Duration::from_secs(40);

/// Lets everybody do everything.
const OPEN_NAMESPACES: &str = "[default]
allow_subscribe_for_client = true
allow_subscribe_for_anonymous = true
allow_publish_for_client = true
allow_publish_for_anonymous = true

[closed]

[half]
allow_subscribe_for_client = true
allow_subscribe_for_anonymous = true
";

pub fn image() -> Option<String> {
    std::env::var("TEST_IMAGE").ok()
}

/// A configuration in which everything but the changes of a test is usual.
#[derive(Clone)]
pub struct ServerConfig {
    variables: BTreeMap<String, String>,
}

impl ServerConfig {
    pub fn new() -> Self {
        let secret_sha256 = hex::encode(Sha256::digest(API_KEY));
        let config = Self {
            variables: BTreeMap::new(),
        };
        config
            // The most detailed level, because the output is searched for secrets.
            .set("LOG", "trace")
            .set("TOKEN_HMAC_SECRET", TOKEN_SECRET)
            // More than one, so that messages cross between them.
            .set("WORKERS", 3)
            .set("ALLOW_ANONYMOUS", true)
            .set("NAMESPACES", OPEN_NAMESPACES)
            .set(
                "API_KEYS",
                format!("[web]\nsecret_sha256 = \"{secret_sha256}\""),
            )
    }

    /// Sets the variable `SOUS_REALTIME_<name>`.
    pub fn set(self, name: &str, value: impl Display) -> Self {
        self.set_standard(&format!("SOUS_REALTIME_{name}"), value)
    }

    /// Sets a variable that is not only for sous-realtime.
    pub fn set_standard(mut self, name: &str, value: impl Display) -> Self {
        self.variables.insert(name.to_owned(), value.to_string());
        self
    }

    pub async fn start(self) -> Server {
        let port = free_port();
        let output = tempfile::tempdir().unwrap();
        let process = server_command(port, &self.variables)
            .stdout(File::create(output.path().join("stdout")).unwrap())
            .stderr(File::create(output.path().join("stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut server = Server {
            process,
            address: format!("127.0.0.1:{port}"),
            container: container_name(port),
            output,
            is_stopped: false,
            http: reqwest::Client::new(),
        };
        server.wait_until_ready().await;
        server
    }
}

/// A running server. When it ends, its output is searched for secrets.
pub struct Server {
    process: Child,
    pub address: String,
    container: String,
    output: TempDir,
    is_stopped: bool,
    http: reqwest::Client,
}

impl Server {
    /// The status of a `GET` without an API key, or `None` when nothing answers.
    pub async fn status(&self, path: &str) -> Option<u16> {
        let url = format!("http://{}{path}", self.address);
        // On a new connection. The server may drop one that has never brought an API key.
        let response = reqwest::get(url).await.ok()?;
        Some(response.status().as_u16())
    }

    /// Calls a method of the server API and returns the whole answer.
    pub async fn call(&self, method: &str, request: Value) -> Value {
        let response = self.request(method, request).header("X-API-Key", API_KEY);
        let response = response.send().await.unwrap();
        assert_eq!(response.status(), 200, "{method}");
        response.json().await.unwrap()
    }

    /// Calls a method of the server API that must work, and returns its result.
    pub async fn result(&self, method: &str, request: Value) -> Value {
        let mut answer = self.call(method, request).await;
        assert!(answer["result"].is_object(), "{method}: {answer}");
        answer["result"].take()
    }

    pub async fn publish(&self, channel: &str, data: impl Into<Value>) {
        let publication = json!({ "channel": channel, "data": data.into() });
        self.result("publish", publication).await;
    }

    /// A request to the server API that has no key yet.
    pub fn request(&self, method: &str, request: Value) -> reqwest::RequestBuilder {
        let url = format!("http://{}/api/{method}", self.address);
        self.http.post(url).json(&request)
    }

    /// Runs another process of the same program next to this server, with the same address.
    pub fn run_beside(&self, command: &str) -> Output {
        if image().is_some() {
            let mut exec = Command::new("docker");
            exec.args(["exec", &self.container, "sous-realtime", command]);
            return output_of(exec);
        }
        let mut process = Command::new(env!("CARGO_BIN_EXE_sous-realtime"));
        process
            .arg(command)
            .env_clear()
            .env("SOUS_REALTIME_LISTEN_ADDR", &self.address);
        output_of(process)
    }

    /// Sends `SIGTERM` without waiting for the exit.
    pub fn request_stop(&self) {
        send_sigterm(&self.process);
    }

    /// Sends `SIGTERM`, expects a successful exit and returns the time it took.
    pub fn stop(mut self) -> Duration {
        self.terminate()
    }

    fn terminate(&mut self) -> Duration {
        self.is_stopped = true;
        let started_at = Instant::now();
        send_sigterm(&self.process);
        let status = loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                break status;
            }
            if started_at.elapsed() > STOP_TIMEOUT {
                self.end();
                panic!("the server ignored SIGTERM:\n{}", self.output());
            }
            thread::sleep(Duration::from_millis(5));
        };
        let duration = started_at.elapsed();
        assert!(status.success(), "{status}:\n{}", self.output());
        self.check_output();
        duration
    }

    async fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        while self.status("/health/ready").await != Some(200) {
            if let Some(status) = self.process.try_wait().unwrap() {
                self.is_stopped = true;
                panic!("the server did not start, {status}:\n{}", self.output());
            }
            assert!(Instant::now() < deadline, "the server did not become ready");
            sleep(Duration::from_millis(20)).await;
        }
    }

    fn output(&self) -> String {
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
        for line in self.output().lines() {
            let leak = [API_KEY, TOKEN_SECRET, CONTENT_MARKER]
                .into_iter()
                .find(|text| line.contains(text));
            assert_eq!(leak, None, "leaked by the server: {line}");
        }
    }

    fn end(&mut self) {
        if image().is_some() {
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
            eprintln!("output of the server {}:\n{}", self.address, self.output());
        } else {
            self.terminate();
        }
    }
}

/// Runs the server with exactly these variables, named without `SOUS_REALTIME_`, until it exits.
pub fn run_to_exit(variables: &[(&str, &str)]) -> Output {
    let variables = variables
        .iter()
        .map(|(name, value)| (format!("SOUS_REALTIME_{name}"), (*value).to_owned()))
        .collect();
    output_of(server_command(free_port(), &variables))
}

/// Waits for the process to end by itself.
fn output_of(mut command: Command) -> Output {
    let process = command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut process = process.spawn().unwrap();
    let deadline = Instant::now() + PATIENCE;
    while process.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            process.kill().unwrap();
            panic!("still running: {command:?}");
        }
        thread::sleep(Duration::from_millis(5));
    }
    process.wait_with_output().unwrap()
}

fn server_command(port: u16, variables: &BTreeMap<String, String>) -> Command {
    let Some(image) = image() else {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sous-realtime"));
        command
            .env_clear()
            .env("SOUS_REALTIME_LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .envs(variables);
        return command;
    };
    // An attached `docker run` forwards signals and returns the exit code of the server.
    let mut command = Command::new("docker");
    command
        .args(["run", "--rm", "--name", &container_name(port)])
        .arg(format!("--publish=127.0.0.1:{port}:8080"))
        .arg("--add-host=host.docker.internal:host-gateway");
    for (name, value) in variables {
        command.args(["--env", name]).env(name, value);
    }
    command.arg(image);
    command
}

fn container_name(port: u16) -> String {
    format!("sous-realtime-e2e-{port}")
}

/// A port that no other test of this process gets. Ports that the system assigns to outgoing
/// connections start above this range.
fn free_port() -> u16 {
    const FIRST: u16 = 10_000;
    const COUNT: u16 = 20_000;
    static USED: AtomicU16 = AtomicU16::new(0);
    // Test runs at the same time start at different ports.
    let offset = (std::process::id() % 200) as u16 * 100;
    loop {
        let number = USED.fetch_add(1, Ordering::Relaxed);
        let port = FIRST + (offset + number) % COUNT;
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
