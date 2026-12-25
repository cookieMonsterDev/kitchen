//! What the tests need around the server. None of it shares code with the server.
//!
//! The server is the built binary, or the Docker image named by `TEST_IMAGE`.

mod client;
mod server;

use std::time::Duration;

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

pub use client::Client;
pub use server::{API_KEY, ServerConfig, run_to_exit};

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

/// Part of published messages, so that a logged one is noticed.
pub const CONTENT_MARKER: &str = "content-marker";
