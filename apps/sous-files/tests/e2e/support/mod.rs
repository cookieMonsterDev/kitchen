//! What the tests need around the server: databases, buckets, a webhook receiver and an
//! API client. None of it shares code with the server.
//!
//! The server is the built binary, or the Docker image named by `TEST_IMAGE`.

mod api;
mod bucket;
mod database;
mod gate;
mod server;
mod webhook_receiver;

use std::time::{Duration, Instant};

use base64::{Engine, prelude::BASE64_STANDARD};
use jiff::Timestamp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::sleep;
use uuid::Uuid;

pub use api::{Answer, Client, send_file};
pub use bucket::{AZURITE, Bucket, GARAGE, SEAWEEDFS};
pub use database::Database;
pub use gate::Gate;
pub use server::{EVENT_TOKEN, Server, ServerConfig, is_image_tested, run_to_exit};
pub use webhook_receiver::{Reply, WEBHOOK_SECRET, WebhookReceiver, serve, webhook_secret_marker};

/// How long a test waits for something that should happen.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// What a completed upload without processing reports.
pub const COMPLETION_EVENTS: [&str; 2] = ["upload.completed", "file.ready"];

/// The same with one job.
pub const JOB_EVENTS: [&str; 3] = ["upload.completed", "job.completed", "file.ready"];

/// Part of the metadata of every upload, so that a logged webhook body is noticed.
pub const METADATA_MARKER: &str = "metadata-marker";

/// The body of a request to upload `file` as plain text to SeaweedFS.
pub fn upload_request(file: &[u8]) -> Value {
    json!({
        "bucket": SEAWEEDFS.alias,
        "key": unique_key("file.txt"),
        "content_type": "text/plain",
        "size": file.len(),
        "owner": "ann",
        "metadata": { "note": METADATA_MARKER },
    })
}

/// A server with the usual configuration. It ends before what it needs, like all variables of
/// one `let`.
pub async fn start_server() -> (Database, WebhookReceiver, Server) {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    (database, receiver, server)
}

/// The tests share the buckets, so each file has a key of its own.
pub fn unique_key(name: &str) -> String {
    format!("e2e/{}/{name}", Uuid::now_v7().simple())
}

pub fn sha256_base64(file: &[u8]) -> String {
    BASE64_STANDARD.encode(Sha256::digest(file))
}

/// Repeats `attempt` until it returns something.
pub async fn eventually<T>(expected: &str, attempt: impl AsyncFn() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(result) = attempt().await {
            return result;
        }
        assert!(Instant::now() < deadline, "waited too long for {expected}");
        sleep(Duration::from_millis(20)).await;
    }
}

pub fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

pub fn time(value: &Value) -> Timestamp {
    text(value).parse().unwrap()
}
