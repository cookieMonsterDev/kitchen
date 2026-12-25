//! Loads a server that speaks Centrifugo's client protocol and server API, and prints what it
//! measured as JSON.
//!
//! ```sh
//! cargo bench -p sous-realtime --bench load -- fanout \
//!     --url http://127.0.0.1:8080 --api-key key --subscribers 1000 --rate 100
//! ```
//!
//! | Scenario | What happens | Its options |
//! | --- | --- | --- |
//! | `idle` | Each connection subscribes to a channel of its own, and nothing follows | `--connections` |
//! | `fanout` | One channel, messages through the server API | `--subscribers`, `--rate` |
//! | `channels` | Many channels, messages through the server API | `--channels`, `--subscribers`, `--rate` |
//! | `publishers` | Many channels, whose subscribers publish the messages | `--channels`, `--subscribers`, `--rate` |
//! | `connect` | Connections open, subscribe and close, as fast as the server allows | `--in-progress`, `--channels` |
//!
//! Messages are due at a fixed rate and are sent late rather than never when the generator or
//! the server falls behind. The latency of a delivery counts from the time when its message was
//! due. `schedule_delay` is the part of it before the message was sent: because the generator
//! was too slow, which `thread_busy_shares` near 1 show, or because all connections to the server
//! API still waited for an answer.
//!
//! While there are messages, the threads look for new data without ever sleeping. On one machine
//! the server would otherwise pay for waking them with each message, a quarter of the cost of a
//! write, which clients on other machines do not cause.
//!
//! `connect` instead starts a connection only when another has ended.
//!
//! With `--cgroup <directory>`, the result has the CPU time and memory of the server during the
//! measured window, which starts after the warm-up.

// `cargo test` and Clippy also build this with `test` set, but without the tests themselves.
// `unit_tests.rs` runs them.
#![cfg_attr(test, allow(dead_code, unused_imports))]

use crate::options::Options;

mod frame;
mod http;
mod options;
mod payload;
mod protocol;
mod run;
mod schedule;
mod server_usage;
mod statistics;
mod worker;

fn main() -> anyhow::Result<()> {
    let options = Options::from_arguments(std::env::args().skip(1))?;
    let result = run::run(options)?;
    println!("{result:#}");
    Ok(())
}
