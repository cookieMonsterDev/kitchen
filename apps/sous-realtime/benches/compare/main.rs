//! Compares sous-realtime with Centrifugo under the same load. It runs on the host and needs
//! only Docker.
//!
//! ```sh
//! cargo bench -p sous-realtime --bench compare -- --quick
//! cargo bench -p sous-realtime --bench compare
//! cargo bench -p sous-realtime --bench compare -- --highest-rate
//! ```
//!
//! | Option | Meaning |
//! | --- | --- |
//! | `--quick` | One short run of each scenario, to check the setup |
//! | `--highest-rate` | Finds the highest rate that each server sustains, instead of a fixed one |
//! | `--p99-limit-ms 100` | The latency up to which it counts as sustained |
//! | `--servers sous-realtime,centrifugo` | One or more servers. `+NAME=value` after one adds an environment variable, and the same server twice shows the noise |
//! | `--scenarios idle,fanout` | Only these scenarios of the [load generator](../load/main.rs) |
//! | `--set rate=500` | Changes an option of the generator in all chosen scenarios |
//! | `--encodings json,protobuf` | Encodings of the client protocol, by default only JSON |
//! | `--payload 128` | Bytes of data in each message |
//! | `--runs 5` | How often each server runs in each scenario |
//! | `--server-cpus 0-1`, `--load-cpus 2-3` | CPUs of Docker for both sides |
//! | `--server-memory-mb 4096` | The memory limit of the server |
//! | `--output <directory>` | Where the file with all raw results goes |
//! | `--no-build` | Uses the images of the last comparison |
//!
//! Each run has a new container for the server and one for the generator, which share a network
//! that has only a loopback interface. The servers take turns (A B, B A, A B, …), so that a
//! machine that gets slower over time does not favor one of them.
//!
//! The messages have two rates. At the light one the CPUs sleep most of the time, and what a
//! message costs depends on how the machine saves power, so only its latencies say much.

// `cargo test` and Clippy also build this with `test` set, but without the tests themselves.
// `unit_tests.rs` runs them.
#![cfg_attr(test, allow(dead_code, unused_imports))]

use std::path::Path;

use crate::{options::Options, runner::Runner};

mod docker;
mod options;
mod runner;
mod saturation;
mod scenarios;
mod servers;
mod table;

fn main() -> anyhow::Result<()> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workspace = workspace.canonicalize()?;
    let options = Options::from_arguments(std::env::args().skip(1), &workspace)?;
    docker::clean_up_on_signals()?;
    Runner::new(options, &workspace)?.run()
}
