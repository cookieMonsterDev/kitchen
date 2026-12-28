use std::{
    collections::BTreeMap,
    fmt::Display,
    fs::{self, File},
    net::{TcpListener, UdpSocket},
    process::{Child, Command, Output, Stdio},
    sync::{
        LazyLock,
        atomic::{AtomicU16, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::time::sleep;
use uuid::Uuid;

use super::{CONTENT_MARKER, PATIENCE, TOKEN_SECRET};

pub const API_KEY: &str = "e2e-api-key-secret";

/// Time for Docker to start a container, which can take long while other tests use all CPUs.
const CONTAINER_START_TIMEOUT: Duration = Duration::from_secs(120);

/// Longer than the default shutdown timeout.
const STOP_TIMEOUT: Duration = Duration::from_secs(40);

/// Lets everybody do everything.
const OPEN_NAMESPACES: &str = "[default]
subscribe = \"everyone\"
publish = \"everyone\"

[closed]

[half]
subscribe = \"everyone\"
";

pub fn image() -> Option<String> {
    std::env::var("TEST_IMAGE").ok()
}

/// The Redis or Valkey that the servers under test share, if they do.
fn redis_url() -> Option<String> {
    std::env::var("TEST_REDIS_URL").ok()
}

/// How many nodes a server under test has. More than one need `TEST_REDIS_URL`.
fn usual_nodes() -> usize {
    std::env::var("TEST_NODES").map_or(1, |nodes| nodes.parse().unwrap())
}

/// A configuration in which everything but the changes of a test is usual.
#[derive(Clone)]
pub struct ServerConfig {
    variables: BTreeMap<String, String>,
    nodes: usize,
}

impl ServerConfig {
    pub fn new() -> Self {
        let secret_sha256 = hex::encode(Sha256::digest(API_KEY));
        let mut config = Self {
            variables: BTreeMap::new(),
            nodes: usual_nodes(),
        };
        if let Some(url) = redis_url() {
            // Its prefix is a new one, so that tests that run at the same time do not meet.
            config = config.with_redis(&url);
        }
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

    /// For what each node does on its own.
    pub fn on_one_node(mut self) -> Self {
        self.nodes = 1;
        self
    }

    /// For what only a node does that shares nothing with others.
    pub fn in_memory(mut self) -> Self {
        for name in ["REDIS_URL", "REDIS_PREFIX"] {
            self.variables.remove(&format!("SOUS_REALTIME_{name}"));
        }
        self.on_one_node()
    }

    /// Shares this Redis with the servers that get a clone of the configuration.
    pub fn with_redis(self, url: &str) -> Self {
        let prefix = format!("test-{}", Uuid::new_v4().simple());
        self.set("REDIS_URL", url).set("REDIS_PREFIX", prefix)
    }

    pub async fn start(self) -> Server {
        self.start_until("/health/ready").await
    }

    /// Does not wait for Redis.
    pub async fn start_unready(self) -> Server {
        self.start_until("/health/live").await
    }

    async fn start_until(self, health_check: &str) -> Server {
        let mut nodes: Vec<_> = (0..self.nodes)
            .map(|_| Node::start(&self.variables))
            .collect();
        for node in &mut nodes {
            while !node.wait_until(health_check).await {
                *node = Node::start(&self.variables);
            }
        }
        Server {
            nodes,
            turn: AtomicUsize::new(0),
            http: reqwest::Client::new(),
        }
    }
}

/// A running server of one or several nodes. Clients and requests get them in turns, so that a test
/// that passes with one node also shows what crosses between several.
pub struct Server {
    nodes: Vec<Node>,
    turn: AtomicUsize,
    http: reqwest::Client,
}

impl Server {
    /// The address of the node whose turn it is.
    pub fn address(&self) -> &str {
        let turn = self.turn.fetch_add(1, Ordering::Relaxed);
        &self.nodes[turn % self.nodes.len()].address
    }

    /// The status of a `GET` without an API key, or `None` when nothing answers.
    pub async fn status(&self, path: &str) -> Option<u16> {
        status(self.address(), path).await
    }

    /// Calls a method of the server API and returns the whole answer.
    pub async fn call(&self, method: &str, request: Value) -> Value {
        let response = self.request(method, request).header("X-API-Key", API_KEY);
        let response = response.send().await.unwrap();
        assert_eq!(response.status(), 200, "{method}");
        response.json().await.unwrap()
    }

    /// Like [`Self::call`], but `None` when the node does not answer.
    pub async fn try_call(&self, method: &str, request: Value) -> Option<Value> {
        let request = self.request(method, request).header("X-API-Key", API_KEY);
        let response = request.timeout(PATIENCE).send().await.ok()?;
        response.json().await.ok()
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

    /// How many clients are subscribed to this channel at this moment, without those that the
    /// server gave up.
    pub async fn count_subscribers(&self, channel: &str) -> u64 {
        let result = self.result("channels", json!({ "pattern": channel })).await;
        let count = &result["channels"][channel]["num_clients"];
        count.as_u64().unwrap_or(0)
    }

    /// A request to the server API that has no key yet.
    pub fn request(&self, method: &str, request: Value) -> reqwest::RequestBuilder {
        let url = format!("http://{}/api/{method}", self.address());
        self.http.post(url).json(&request)
    }

    /// Runs another process of the same program next to the first node, with the same address.
    pub fn run_beside(&self, command: &str) -> Output {
        let node = &self.nodes[0];
        if image().is_some() {
            let mut exec = Command::new("docker");
            exec.args(["exec", &node.container, "sous-realtime", command]);
            return output_of(exec);
        }
        let mut process = Command::new(env!("CARGO_BIN_EXE_sous-realtime"));
        process
            .arg(command)
            .env_clear()
            .env("SOUS_REALTIME_LISTEN_ADDR", &node.address);
        output_of(process)
    }

    /// Sends `SIGTERM` without waiting for the exit.
    pub fn request_stop(&self) {
        self.signal("TERM");
    }

    /// Ends the server without giving it a chance to do anything.
    pub fn kill(mut self) {
        for node in &mut self.nodes {
            node.is_stopped = true;
            node.end();
            node.check_output();
        }
    }

    /// Lets the server do nothing until [`Self::resume`].
    pub fn pause(&self) {
        self.signal("STOP");
    }

    pub fn resume(&self) {
        self.signal("CONT");
    }

    fn signal(&self, name: &str) {
        for node in &self.nodes {
            send_signal(&node.process, name);
        }
    }

    /// The memory that the first node uses now, in bytes.
    pub fn memory(&self) -> u64 {
        let node = &self.nodes[0];
        let process = node.process.id().to_string();
        let output = if image().is_some() {
            let mut command = Command::new("docker");
            command
                .args(["top", &node.container, "-o", "pid,rss"])
                .output()
        } else {
            let mut command = Command::new("ps");
            command.args(["-o", "pid,rss", "-p", &process]).output()
        };
        // The numbers come after the names of the columns.
        let table = String::from_utf8(output.unwrap().stdout).unwrap();
        let kilobytes = table.split_whitespace().last().unwrap();
        kilobytes.parse::<u64>().unwrap() * 1024
    }

    /// Sends `SIGTERM`, expects a successful exit and returns the time it took.
    pub fn stop(mut self) -> Duration {
        self.request_stop();
        let durations = self.nodes.iter_mut().map(Node::wait_for_exit);
        durations.max().unwrap()
    }
}

/// How long to wait for a server that has just been started.
fn start_patience() -> Duration {
    if image().is_some() {
        CONTAINER_START_TIMEOUT + PATIENCE
    } else {
        PATIENCE
    }
}

/// The status of a `GET`, or `None` when nothing answers.
async fn status(address: &str, path: &str) -> Option<u16> {
    // On a new connection. The server may drop one that has never brought an API key.
    let response = reqwest::get(format!("http://{address}{path}")).await.ok()?;
    Some(response.status().as_u16())
}

/// One process of the server. When it ends, its output is searched for secrets.
struct Node {
    process: Child,
    address: String,
    container: String,
    output: TempDir,
    is_stopped: bool,
}

impl Node {
    fn start(variables: &BTreeMap<String, String>) -> Self {
        let port = free_port();
        let output = tempfile::tempdir().unwrap();
        let process = server_command(port, variables)
            .stdout(File::create(output.path().join("stdout")).unwrap())
            .stderr(File::create(output.path().join("stderr")).unwrap())
            .spawn()
            .unwrap();
        Self {
            process,
            address: format!("127.0.0.1:{port}"),
            container: container_name(port),
            output,
            is_stopped: false,
        }
    }

    /// Expects a successful exit and returns the time it took. The caller has sent `SIGTERM`, and
    /// nobody may send more: after a third one, `docker run` would exit and leave its container
    /// running.
    fn wait_for_exit(&mut self) -> Duration {
        self.is_stopped = true;
        let started_at = Instant::now();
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

    /// Returns whether the health check succeeds, or else the port was taken by something else in the
    /// meantime.
    async fn wait_until(&mut self, health_check: &str) -> bool {
        let deadline = Instant::now() + start_patience();
        while status(&self.address, health_check).await != Some(200) {
            if let Some(status) = self.process.try_wait().unwrap() {
                self.is_stopped = true;
                let output = self.output();
                if output.contains("Address already in use") {
                    return false;
                }
                panic!("the server did not start, {status}:\n{output}");
            }
            assert!(Instant::now() < deadline, "the server did not become ready");
            sleep(Duration::from_millis(20)).await;
        }
        true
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
            assert!(!line.contains("panicked at"), "{line}");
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

impl Drop for Node {
    fn drop(&mut self) {
        if self.is_stopped {
            return;
        }
        if thread::panicking() {
            self.end();
            eprintln!("output of the server {}:\n{}", self.address, self.output());
        } else {
            send_signal(&self.process, "TERM");
            self.wait_for_exit();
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
    let deadline = Instant::now() + start_patience();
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
        .arg(run_label())
        .arg(format!("--publish=127.0.0.1:{port}:8080"))
        .arg("--add-host=host.docker.internal:host-gateway");
    for (name, value) in variables {
        command.args(["--env", name]).env(name, value);
    }
    command.arg(image);
    command
}

/// An option of `docker run`, with which scripts/test-e2e.sh finds what interrupted tests leave.
pub fn run_label() -> String {
    let run = std::env::var("TEST_RUN").unwrap_or_default();
    format!("--label=sous-realtime-test-run={run}")
}

/// Most runs use the same ports, so the name also has the process. Otherwise a container that an
/// interrupted run left behind would be in the way of all later ones.
fn container_name(port: u16) -> String {
    format!("sous-realtime-e2e-{}-{port}", std::process::id())
}

/// A port that no other of these tests gets, also when several runs share the machine. Ports that
/// the system assigns to backends and outgoing connections start above all of these.
pub fn free_port() -> u16 {
    const COUNT: u16 = 1_000;
    /// Claims a range for this process until it ends, by its first port. The claim is for UDP, so
    /// that a server can still use the port. The tests of sous-files claim theirs in the same way.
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

fn send_signal(process: &Child, name: &str) {
    let sent = Command::new("kill")
        .args([&format!("-{name}"), &process.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
}
