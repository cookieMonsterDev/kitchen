//! What the tests need around the server. None of it shares code with the server.
//!
//! The server is the built binary, or the Docker image named by `TEST_IMAGE`.

mod client;
mod http;
mod proxy;
mod random;
mod reader;
mod redis;
mod server;
mod stream;
mod token;
mod webhooks;

use std::time::{Duration, Instant};

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use tokio::time::sleep;

pub use client::Client;
pub use http::{HttpConnection, serve};
pub use proxy::Proxy;
pub use random::Random;
pub use reader::{Event, Reader, publish_numbers};
pub use redis::Redis;
pub use server::{API_KEY, Server, ServerConfig, run_to_exit};
pub use stream::StreamClient;
pub use token::{TOKEN_SECRET, seconds_from_now, start_what_ends_soon, token};
pub use webhooks::{WebhookBackend, failure};

/// Lets this process have as many connections as the system allows. The usual limit is close to
/// what some tests need.
pub fn allow_open_files() {
    let maximum = getrlimit(Resource::Nofile).maximum;
    let raised = Rlimit {
        current: maximum,
        maximum,
    };
    setrlimit(Resource::Nofile, raised).unwrap();
}

/// How long a test waits for something that should happen.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Waits for something that no message announces.
pub async fn wait_until(what: &str, is_true: impl AsyncFn() -> bool) {
    wait_at_most(PATIENCE, what, is_true).await;
}

/// Like [`wait_until`], for what takes longer.
pub async fn wait_at_most(time: Duration, what: &str, is_true: impl AsyncFn() -> bool) {
    let deadline = Instant::now() + time;
    while !is_true().await {
        assert!(Instant::now() < deadline, "still not: {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// Part of published messages, so that a logged one is noticed.
pub const CONTENT_MARKER: &str = "content-marker";
