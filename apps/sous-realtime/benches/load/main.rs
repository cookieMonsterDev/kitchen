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
//! | `recovery` | Like `channels`, but the window starts with an outage of all connections. Then the clients come back and recover, while messages go on | those of `channels`, `--outage`, `--in-progress` |
//! | `presence` | Subscribers leave their channels and come back, while the server API is asked who is there | those of `channels`, `--presence-reads` |
//! | `activity` | Some subscribers of each channel begin, renew twice and end what they do, one step after another | those of `channels`, `--active`, `--activity` |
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
//! `connect` instead starts a connection only when another has ended. In `recovery`, too, at most
//! `--in-progress` clients connect at a time. One that fails tries again after a delay that grows,
//! as the official SDKs do. The latency of a recovery counts from the end of the outage.
//!
//! At the end of `presence`, the server must know for each channel who is in it.
//!
//! `--url` takes the nodes of a server, separated by commas. The API and all clients that publish or
//! begin an activity use the first one, and the subscribers of each channel are on all of them. In
//! `presence`, those of all nodes come and go. After an outage, clients come back to another node.
//!
//! With `--cgroup <directory>`, the result has the CPU time and memory of the server during the
//! measured window, which starts after the warm-up. In `recovery` it is the time from the end of the
//! outage until all clients are back. `--redis-cgroup` does the same for Redis.

// `cargo test` and Clippy also build this with `test` set, but without the tests themselves.
// `unit_tests.rs` runs them.
#![cfg_attr(test, allow(dead_code, unused_imports))]

use crate::options::Options;

mod frame;
mod http;
mod options;
mod payload;
mod presence;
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
