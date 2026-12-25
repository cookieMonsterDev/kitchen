//! Compares sous-realtime with Centrifugo under the same load. It runs on the host and needs
//! only Docker.
//!
//! ```sh
//! cargo bench -p sous-realtime --bench compare -- --quick --complete
//! cargo bench -p sous-realtime --bench compare -- --complete
//! ```
//!
//! | Option | Meaning |
//! | --- | --- |
//! | `--quick` | One short run of each scenario, to check the setup |
//! | `--complete` | All that the documentation shows: fixed rates and the highest ones, and the scenarios about messages on one node also in Protobuf |
//! | `--highest-rate` | Finds the highest rate that each server sustains, instead of fixed ones |
//! | `--servers sous-realtime,centrifugo` | One or more servers. `+NAME=value` after one adds an environment variable, and the same server twice shows the noise |
//! | `--scenarios idle,fanout` | Only these scenarios of the [load generator](../load/main.rs) |
//! | `--set rate=500` | Changes an option of the generator that is a number, such as `payload`, in all chosen scenarios |
//! | `--nodes 2` | Only the scenarios with so many nodes, 1 or 2 |
//! | `--encodings json,protobuf` | Encodings of the client protocol for all chosen scenarios, by default only JSON |
//! | `--runs 5` | How often each server runs in each scenario |
//! | `--server-cpus 0-1`, `--load-cpus 2-3` | CPUs of Docker for both sides |
//! | `--redis-cpus 4` | The CPU of Redis, only for scenarios with several nodes |
//! | `--output <directory>` | Where the results go, by default a new directory in `target/sous-realtime-benchmark` |
//!
//! The directory of the results has:
//!
//! - `documentation.md`, the tables for the page about performance, and how many deliveries were lost
//!   or duplicated;
//! - `details.md`, all metrics of each scenario;
//! - `comparison.json`, the machine, the commit and the images of each call;
//! - a file for each run, with its settings and all that the generator has measured.
//!
//! Each run is kept as soon as it ends. When `--output` has results already, the comparison goes on
//! with the same images and measures only what is missing, also the runs that have failed. It
//! refuses results that were measured with other settings.
//!
//! Each run has a new container for the server and one for the generator, which share a network
//! that has only a loopback interface. The servers take turns (A B, B A, A B, …), so that a
//! machine that gets slower over time does not favor one of them.
//!
//! Two nodes divide the CPUs and the memory of the server evenly, so they have as much as one node
//! has alone. Redis comes on top with its own CPU, and its CPU time is in the tables too. Messages
//! are published on the first node, and half of the subscribers of each channel are on the second.
//! All containers share the one loopback interface.
//!
//! In `activity` the servers do not do the same. The page about performance has the differences.
//!
//! Centrifugo has the buffers that its documentation recommends for little memory only in `idle`.
//! This compares them with the default ones in another scenario:
//!
//! ```sh
//! cargo bench -p sous-realtime --bench compare -- --scenarios recovery --servers \
//!     sous-realtime,centrifugo,centrifugo+CENTRIFUGO_WEBSOCKET_USE_WRITE_BUFFER_POOL=true+CENTRIFUGO_WEBSOCKET_READ_BUFFER_SIZE=512
//! ```
//!
//! The comparison builds the images `sous-realtime-bench:server` and `sous-realtime-bench:load`, and
//! starts them by their ID. If another build takes these names meanwhile, runs fail, but none
//! measures the wrong program.
//!
//! The messages have two fixed rates. At the light one the CPUs sleep most of the time, and what a
//! message costs depends on how the machine saves power, so only its latencies say much.
//!
//! The search for the highest rate starts at the heavy one. It goes up or down in large steps until
//! it is between two rates, and then divides the distance. The later searches of the same server
//! start near its last result.

// `cargo test` and Clippy also build this with `test` set, but without the tests themselves.
// `unit_tests.rs` runs them.
#![cfg_attr(test, allow(dead_code, unused_imports))]

use std::path::Path;

use crate::{options::Options, runner::Runner};

mod docker;
mod options;
mod report;
mod results;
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
