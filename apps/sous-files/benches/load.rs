//! Measures nodes that share a database under a mix of requests: 10% create an upload, 10% ask
//! for the check of one whose file has arrived, and 80% read one.
//!
//! ```sh
//! cargo bench -p sous-files --bench load -- --nodes 3 --rates 1000,5000,10000
//! ```
//!
//! With `--unreported 1000` it measures instead how long that many files wait when nobody asks
//! for their checks. With `SOUS_FILES_DATABASE_URL`, which must name an empty database, the nodes
//! use PostgreSQL instead of SQLite. With `--telemetry metrics` they also record metrics, which
//! they export once a minute, and with `--telemetry full` they export traces and logs too.
//!
//! The bucket, the receiver of the webhooks and the collector of telemetry are stubs in this
//! process, so the results are about sous-files and its database. Requests start at a fixed rate,
//! also when earlier ones are not answered yet, and their time counts from the moment when they
//! should have started.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Display,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use rand::RngExt;
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    task::JoinSet,
    time::{sleep, timeout},
};

const FILE: &str = "hello";

/// The event, and the row of the results with the time until it arrives.
const COMPLETED: &str = "upload.completed";

/// Each may use half of the slots of a node, so one alone could not fill it.
const API_KEYS: usize = 4;

/// What a node exports.
#[derive(Clone, Copy, Debug)]
enum Telemetry {
    Off,
    Metrics,
    Full,
}

const TICK: Duration = Duration::from_millis(1);

/// How long the start of a node may take, and the last events after the load has ended.
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Debug)]
struct Options {
    nodes: usize,
    /// Requests per second to all nodes together, one after the other.
    rates: Vec<u64>,
    seconds: u64,
    warm_up_seconds: u64,
    buckets: u64,
    /// Uploads that exist before the measurement.
    uploads: u64,
    /// How long the bucket and the webhook endpoint take for an answer.
    answer_milliseconds: u64,
    /// Webhooks that a node sends at the same time, if not the default.
    deliveries: Option<u64>,
    /// Uploads that only scheduled checks find. They take the place of all others.
    unreported: u64,
    telemetry: Telemetry,
}

impl Options {
    fn from_arguments() -> Self {
        let mut options = Self {
            nodes: 1,
            rates: vec![1000, 5000, 10_000],
            seconds: 30,
            warm_up_seconds: 5,
            buckets: 1,
            uploads: 20_000,
            answer_milliseconds: 20,
            deliveries: None,
            unreported: 0,
            telemetry: Telemetry::Off,
        };
        // Cargo adds `--bench`.
        let mut arguments = std::env::args().skip(1).filter(|name| name != "--bench");
        while let Some(name) = arguments.next() {
            let value = arguments.next().unwrap_or_default();
            let number = || {
                value
                    .parse()
                    .unwrap_or_else(|_| panic!("{name} needs a number"))
            };
            match name.as_str() {
                "--nodes" => options.nodes = number() as usize,
                "--rates" => {
                    let rates = value.split(',').map(|rate| rate.parse().unwrap());
                    options.rates = rates.collect();
                }
                "--seconds" => options.seconds = number(),
                "--warm-up" => options.warm_up_seconds = number(),
                "--buckets" => options.buckets = number(),
                "--uploads" => options.uploads = number(),
                "--answer-milliseconds" => options.answer_milliseconds = number(),
                "--deliveries" => options.deliveries = Some(number()),
                "--unreported" => options.unreported = number(),
                "--telemetry" => {
                    options.telemetry = match value.as_str() {
                        "off" => Telemetry::Off,
                        "metrics" => Telemetry::Metrics,
                        "full" => Telemetry::Full,
                        _ => panic!("{name} needs off, metrics or full"),
                    };
                }
                _ => panic!("unknown option {name}"),
            }
        }
        options
    }
}

#[tokio::main]
async fn main() {
    let mut options = Options::from_arguments();
    if options.unreported > 0 {
        (options.uploads, options.rates) = (options.unreported, vec![]);
    }
    let world = World::start(&options).await;
    world.create_uploads(options.uploads).await;
    println!("{options:?}\n");
    println!("| Rate | What | Done per second | p50 | p95 | p99 | Longest | Refused |");
    println!("| --- | --- | --- | --- | --- | --- | --- | --- |");
    if options.unreported > 0 {
        let started_at = Instant::now();
        world.results.reset();
        world.await_unreported();
        // A node starts 50 scheduled checks per second for each bucket.
        let patience = PATIENCE + Duration::from_secs(options.unreported / 50);
        world.drain(patience).await;
        world.results.note_rates(started_at.elapsed());
        world.results.print(0);
        return;
    }
    let mut notes = Vec::new();
    for &rate in &options.rates {
        world.load(rate, options.warm_up_seconds).await;
        world.results.reset();
        let cpu_before = world.cpu_seconds();
        let started_at = Instant::now();
        world.load(rate, options.seconds).await;
        let duration = started_at.elapsed();
        let cores = (world.cpu_seconds() - cpu_before) / duration.as_secs_f64();
        world.results.note_rates(duration);
        world.drain(PATIENCE).await;
        world.results.print(rate);
        let memory = world.peak_memory.swap(0, Ordering::Relaxed) / 1024;
        notes.push(format!("| {rate} | {cores:.2} | {memory} MiB |"));
    }
    println!("\n| Rate | CPU cores | Peak memory of a node |");
    println!("| --- | --- | --- |");
    for note in notes {
        println!("{note}");
    }
}

struct Node {
    process: Child,
    url: String,
}

struct World {
    http: reqwest::Client,
    nodes: Vec<Node>,
    buckets: u64,
    stubs: Arc<Stubs>,
    results: Arc<Results>,
    uploads: Mutex<Uploads>,
    next: AtomicU64,
    /// The highest resident memory of any node, in KiB.
    peak_memory: Arc<AtomicU64>,
    _directory: tempfile::TempDir,
}

/// The bucket and the receiver of webhooks.
#[derive(Default)]
struct Stubs {
    answer_delay: Duration,
    files: Mutex<HashSet<String>>,
    /// When the check of an upload was asked for, or when it was created if nobody asks.
    waits_since: Mutex<HashMap<String, Instant>>,
    results: Arc<Results>,
}

#[derive(Clone)]
struct Upload {
    id: String,
    key: String,
    api_key: usize,
}

#[derive(Default)]
struct Uploads {
    waiting: Vec<Upload>,
    all: Vec<Upload>,
}

impl World {
    async fn start(options: &Options) -> Arc<Self> {
        let stubs = Arc::new(Stubs {
            answer_delay: Duration::from_millis(options.answer_milliseconds),
            ..Stubs::default()
        });
        let router = Router::new()
            .route("/{bucket}/{*key}", get(answer_as_bucket))
            .route("/webhooks", post(receive_event))
            .route("/v1/{kind}", post(receive_telemetry))
            .with_state(Arc::clone(&stubs));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stubs_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sous-files.db");
        let nodes = (0..options.nodes).map(|_| start_node(&database, &stubs_url, options));
        let nodes: Vec<_> = nodes.collect();
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(4096)
            .build()
            .unwrap();
        for node in &nodes {
            let ready = timeout(PATIENCE, wait_until_ready(&http, &node.url));
            ready.await.expect("a node does not start");
        }
        let peak_memory = Arc::new(AtomicU64::new(0));
        let ids: Vec<_> = nodes.iter().map(|node| node.process.id()).collect();
        tokio::spawn(watch_memory(ids, Arc::clone(&peak_memory)));
        Arc::new(Self {
            http,
            nodes,
            buckets: options.buckets,
            results: Arc::clone(&stubs.results),
            stubs,
            uploads: Mutex::default(),
            next: AtomicU64::new(0),
            peak_memory,
            _directory: directory,
        })
    }

    async fn create_uploads(&self, count: u64) {
        let creates = stream::iter(0..count);
        creates
            .for_each_concurrent(256, |_| self.create(Instant::now()))
            .await;
    }

    /// Starts this many requests per second, and waits for the last answer.
    async fn load(self: &Arc<Self>, rate: u64, seconds: u64) {
        let started_at = Instant::now();
        let total = rate * seconds;
        let mut tasks = JoinSet::new();
        let mut sent = 0;
        while sent < total {
            let due = (started_at.elapsed().as_secs_f64() * rate as f64) as u64;
            while sent < due.min(total) {
                let should_start_at =
                    started_at + Duration::from_secs_f64(sent as f64 / rate as f64);
                let world = Arc::clone(self);
                tasks.spawn(async move { world.request(should_start_at).await });
                sent += 1;
            }
            while tasks.try_join_next().is_some() {}
            sleep(TICK).await;
        }
        tasks.join_all().await;
    }

    async fn request(&self, should_start_at: Instant) {
        let choice = rand::rng().random_range(0..10);
        match choice {
            0 => self.create(should_start_at).await,
            1 => self.check(should_start_at).await,
            _ => self.read(should_start_at).await,
        }
    }

    async fn create(&self, should_start_at: Instant) {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let api_key = number as usize % API_KEYS;
        let key = format!("load/{number}.txt");
        let body = json!({
            "bucket": format!("files-{}", number % self.buckets),
            "key": key,
            "content_type": "text/plain",
            "size": FILE.len(),
            "owner": format!("owner-{}", number % 1000),
        });
        let request = self
            .api(Method::POST, "/v1/uploads", api_key)
            .header("idempotency-key", &key)
            .json(&body);
        if let Some(answer) = self
            .results
            .record("create", should_start_at, request)
            .await
        {
            let id = answer["id"].as_str().unwrap().to_owned();
            // As if the client had sent it.
            self.stubs.files.lock().unwrap().insert(key.clone());
            let upload = Upload { id, key, api_key };
            let mut uploads = self.uploads.lock().unwrap();
            uploads.waiting.push(upload.clone());
            uploads.all.push(upload);
        }
    }

    async fn check(&self, should_start_at: Instant) {
        let upload = self.uploads.lock().unwrap().waiting.pop();
        let Some(upload) = upload else {
            return self.read(should_start_at).await;
        };
        {
            let mut waits_since = self.stubs.waits_since.lock().unwrap();
            waits_since.insert(upload.id.clone(), Instant::now());
        }
        let path = format!("/v1/uploads/{}/check", upload.id);
        let request = self.api(Method::POST, &path, upload.api_key);
        let answer = self.results.record("check", should_start_at, request);
        if answer.await.is_none() {
            self.stubs.waits_since.lock().unwrap().remove(&upload.id);
            self.uploads.lock().unwrap().waiting.push(upload);
        }
    }

    async fn read(&self, should_start_at: Instant) {
        let upload = {
            let uploads = self.uploads.lock().unwrap();
            uploads.all[rand::rng().random_range(0..uploads.all.len())].clone()
        };
        let path = format!("/v1/uploads/{}", upload.id);
        let request = self.api(Method::GET, &path, upload.api_key);
        let answer = self.results.record("read", should_start_at, request).await;
        assert!(answer.is_none_or(|answer| answer["key"] == upload.key));
    }

    fn api(&self, method: Method, path: &str, api_key: usize) -> RequestBuilder {
        let node = &self.nodes[rand::rng().random_range(0..self.nodes.len())];
        self.http
            .request(method, format!("{}{path}", node.url))
            .bearer_auth(api_key_secret(api_key))
    }

    /// Starts the clock for all uploads, which were created just now.
    fn await_unreported(&self) {
        let now = Instant::now();
        let uploads = std::mem::take(&mut self.uploads.lock().unwrap().waiting);
        let mut waits_since = self.stubs.waits_since.lock().unwrap();
        waits_since.extend(uploads.into_iter().map(|upload| (upload.id, now)));
    }

    /// Waits until every upload that should complete has done so.
    async fn drain(&self, patience: Duration) {
        let deadline = Instant::now() + patience;
        loop {
            let left = self.stubs.waits_since.lock().unwrap().len();
            if left == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{left} uploads have not completed"
            );
            sleep(Duration::from_millis(50)).await;
        }
    }

    fn cpu_seconds(&self) -> f64 {
        let ids = self.nodes.iter().map(|node| node.process.id());
        ids.map(|id| {
            // Such as `1:02.33` or `00:01:02`.
            let time = ps("cputime=", id);
            let parts = time
                .split(':')
                .map(|part| part.parse::<f64>().unwrap_or(0.0));
            parts.fold(0.0, |total, part| total * 60.0 + part)
        })
        .sum()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.process.kill();
    }
}

async fn wait_until_ready(http: &reqwest::Client, url: &str) {
    let ready = format!("{url}/health/ready");
    while http
        .get(&ready)
        .send()
        .await
        .map_or(true, |answer| !answer.status().is_success())
    {
        sleep(Duration::from_millis(50)).await;
    }
}

fn start_node(database: &std::path::Path, stubs_url: &str, options: &Options) -> Node {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = port.local_addr().unwrap();
    drop(port);
    let aliases: Vec<_> = (0..options.buckets)
        .map(|number| format!("files-{number}"))
        .collect();
    let buckets = aliases.iter().map(|alias| {
        format!(
            "[{alias}]\nprovider = \"garage\"\nbucket = \"{alias}\"\nendpoint = \"{stubs_url}\"\n\
             access_key_id = \"load\"\nsecret_access_key = \"load\"\n"
        )
    });
    let api_keys = (0..API_KEYS).map(|number| {
        let secret_sha256 = hex::encode(Sha256::digest(api_key_secret(number)));
        format!(
            "[load-{number}]\nsecret_sha256 = \"{secret_sha256}\"\nbuckets = {aliases:?}\n\
             requests_per_second = 1000000\nmax_waiting_uploads = 100000000\n\
             max_waiting_uploads_per_owner = 100000000\n"
        )
    });
    // Scheduled checks would find the files of the other uploads before their turn.
    let first_check_seconds = if options.unreported > 0 { 30 } else { 3600 };
    let process = Command::new(env!("CARGO_BIN_EXE_sous-files"))
        .env_clear()
        .env("SOUS_FILES_DATABASE_PATH", database)
        .envs(std::env::vars().filter(|(name, _)| name == "SOUS_FILES_DATABASE_URL"))
        .env("SOUS_FILES_LISTEN_ADDR", address.to_string())
        .env("SOUS_FILES_BUCKETS", buckets.collect::<String>())
        .env("SOUS_FILES_API_KEYS", api_keys.collect::<String>())
        .env("SOUS_FILES_WEBHOOK_URL", format!("{stubs_url}/webhooks"))
        .env(
            "SOUS_FILES_WEBHOOK_SECRETS",
            "whsec_bG9hZC10ZXN0LXNlY3JldC13aXRoLTMyLWJ5dGVzLi4=",
        )
        .env(
            "SOUS_FILES_FIRST_CHECK_SECONDS",
            first_check_seconds.to_string(),
        )
        .envs(options.deliveries.map(|number| {
            let name = "SOUS_FILES_MAX_CONCURRENT_DELIVERIES";
            (name, number.to_string())
        }))
        .envs(telemetry_variables(options.telemetry, stubs_url))
        .env("SOUS_FILES_LOG", "warn")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    Node {
        process,
        url: format!("http://{address}"),
    }
}

fn telemetry_variables(telemetry: Telemetry, stubs_url: &str) -> Vec<(&'static str, &str)> {
    let mut variables = vec![
        ("SOUS_FILES_OTEL_ENABLED", "true"),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", stubs_url),
    ];
    match telemetry {
        Telemetry::Off => return vec![],
        Telemetry::Metrics => variables.extend([
            ("OTEL_TRACES_EXPORTER", "none"),
            ("OTEL_LOGS_EXPORTER", "none"),
        ]),
        Telemetry::Full => {}
    }
    variables
}

fn api_key_secret(number: usize) -> String {
    format!("load-test-{number}")
}

async fn answer_as_bucket(
    State(stubs): State<Arc<Stubs>>,
    Path((_, key)): Path<(String, String)>,
) -> Response {
    sleep(stubs.answer_delay).await;
    let is_stored = stubs.files.lock().unwrap().contains(&key);
    if is_stored {
        let headers = [
            (header::CONTENT_TYPE, "text/plain"),
            (header::ETAG, "\"load\""),
        ];
        (headers, FILE).into_response()
    } else {
        (StatusCode::NOT_FOUND, "<Code>NoSuchKey</Code>").into_response()
    }
}

async fn receive_event(State(stubs): State<Arc<Stubs>>, Json(event): Json<Value>) -> StatusCode {
    if event["type"] == COMPLETED {
        let id = event["data"]["upload"]["id"].as_str().unwrap();
        let waits_since = stubs.waits_since.lock().unwrap().remove(id);
        if let Some(waits_since) = waits_since {
            stubs.results.add(COMPLETED, waits_since.elapsed());
        }
    }
    sleep(stubs.answer_delay).await;
    StatusCode::NO_CONTENT
}

/// Reads the whole body, so that the connection can be used again.
async fn receive_telemetry(_body: Bytes) {}

async fn watch_memory(processes: Vec<u32>, peak: Arc<AtomicU64>) {
    loop {
        for &id in &processes {
            let memory = ps("rss=", id).parse().unwrap_or(0);
            peak.fetch_max(memory, Ordering::Relaxed);
        }
        sleep(Duration::from_millis(500)).await;
    }
}

fn ps(column: &str, process: u32) -> String {
    let output = Command::new("ps")
        .args(["-o", column, "-p", &process.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[derive(Default)]
struct Results(Mutex<BTreeMap<&'static str, Outcomes>>);

#[derive(Default)]
struct Outcomes {
    latencies: Vec<Duration>,
    per_second: f64,
    /// The number of answers other than success by status, where 0 stands for no answer.
    refusals: BTreeMap<u16, u64>,
}

impl Results {
    fn reset(&self) {
        self.0.lock().unwrap().clear();
    }

    fn add(&self, kind: &'static str, latency: Duration) {
        let mut results = self.0.lock().unwrap();
        results.entry(kind).or_default().latencies.push(latency);
    }

    /// Sends the request, and returns the answer when it is a success.
    async fn record(
        &self,
        kind: &'static str,
        should_start_at: Instant,
        request: RequestBuilder,
    ) -> Option<Value> {
        let answer = match request.send().await {
            Ok(answer) if answer.status().is_success() => answer.json().await.map_err(|_| 0),
            Ok(answer) => Err(answer.status().as_u16()),
            Err(_) => Err(0),
        };
        let latency = should_start_at.elapsed();
        match answer {
            Ok(answer) => {
                self.add(kind, latency);
                Some(answer)
            }
            Err(status) => {
                let mut results = self.0.lock().unwrap();
                *results
                    .entry(kind)
                    .or_default()
                    .refusals
                    .entry(status)
                    .or_default() += 1;
                None
            }
        }
    }

    /// To call when the load ends, because uploads still complete after that.
    fn note_rates(&self, duration: Duration) {
        for outcomes in self.0.lock().unwrap().values_mut() {
            outcomes.per_second = outcomes.latencies.len() as f64 / duration.as_secs_f64();
        }
    }

    fn print(&self, rate: u64) {
        for (kind, outcomes) in &mut *self.0.lock().unwrap() {
            outcomes.latencies.sort_unstable();
            let refusals = outcomes.refusals.iter();
            let refusals: Vec<_> = refusals
                .map(|(status, count)| format!("{count} with {status}"))
                .collect();
            let refusals = if refusals.is_empty() {
                "none".to_owned()
            } else {
                refusals.join(", ")
            };
            println!(
                "| {rate} | {kind} | {:.0} | {} | {} | {} | {} | {refusals} |",
                outcomes.per_second,
                percentile(&outcomes.latencies, 0.5),
                percentile(&outcomes.latencies, 0.95),
                percentile(&outcomes.latencies, 0.99),
                percentile(&outcomes.latencies, 1.0),
            );
        }
    }
}

/// The value below which this share of the sorted ones lies.
fn percentile(sorted: &[Duration], share: f64) -> impl Display {
    let index = (sorted.len() as f64 * share) as usize;
    let value = sorted.get(index.min(sorted.len().saturating_sub(1)));
    value.map_or("-".to_owned(), |value| {
        format!("{:.1} ms", value.as_secs_f64() * 1000.0)
    })
}
