//! Compares sous-push with Gorush, and measures sous-push alone. It runs on the host and needs only
//! Docker with 6 CPUs. All providers are [simulated](../../simulator/main.rs).
//!
//! ```sh
//! cargo bench -p sous-push --bench compare -- --quick
//! cargo bench -p sous-push --bench compare
//! ```
//!
//! | Option | Meaning |
//! | --- | --- |
//! | `--quick` | One short run of each scenario with few devices, to check the setup |
//! | `--servers sous-push,gorush` | By default `sous-push`, `sous-push-postgres`, `gorush` and `gorush-grpc`. `+NAME=value` after one adds an environment variable, and `sous-push@before` is the image `sous-push-bench:before` |
//! | `--scenarios single,many` | Only these [scenarios](scenarios.rs) |
//! | `--runs 5` | How often each server runs in each scenario |
//! | `--shorten 3` | Each run sends only a third of the messages |
//! | `--connections 512` | Connections of the generator to the server |
//! | `--devices 1000000` | How many devices are registered |
//! | `--output <directory>` | Where the results go, by default a new directory in `target/sous-push-benchmark` |
//!
//! The directory of the results has:
//!
//! - `documentation.md`, the tables for the page about performance, the targets and whether they are
//!   met;
//! - `details.md`, all metrics of each scenario;
//! - `comparison.json`, the machine, the commit and the images of each call;
//! - a file for each run, with its settings and all that the generator has measured.
//!
//! Each run is kept as soon as it ends. When `--output` has results already, the comparison goes on
//! with the same images and measures only what is missing, also the runs that have failed. It refuses
//! results that were measured with other settings.
//!
//! The servers take turns (A B, B A, A B, …), so that a machine that gets slower over time does not
//! favor one of them. Each run has new containers for the server, its database, the simulated
//! providers and the [generator](../load/main.rs), each with CPUs of its own. sous-push starts with a
//! copy of a database in which the devices are registered.
//!
//! All containers are in an internal network without a way out. There, the names of the real
//! providers lead to the simulated ones, and both servers trust the certificate of these through a
//! setting. So both take the same path, and neither can reach a real provider.
//!
//! What a reader of the results has to know:
//!
//! - Gorush has the settings of [`servers`](servers.rs), which let it send much faster than its
//!   defaults.
//! - Gorush does not store messages. It loses those that wait when it stops.
//! - Gorush writes a line to its log for each HTTP request, also with the log level `error`.
//! - Gorush gets the tokens in each request. sous-push gets users, and finds their devices.
//! - The CPU time of sous-push has that of PostgreSQL in it, where it is used.
//! - The simulated Apple allows as many streams from the first request on. The real one allows one
//!   until it has seen the first token.
//! - The containers of the generator and the simulated providers must not be busy. A run in which one
//!   was has an asterisk.

// `cargo test` and Clippy also build this with `test` set, but without the tests themselves.
// `unit_tests.rs` runs them.
#![cfg_attr(test, allow(dead_code, unused_imports))]

use std::path::Path;

use crate::{options::Options, runner::Runner};

mod docker;
mod limit;
mod options;
mod report;
mod results;
mod runner;
mod scenarios;
mod servers;
mod table;

fn main() -> anyhow::Result<()> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workspace = workspace.canonicalize()?;
    let options = Options::from_arguments(std::env::args().skip(1), &workspace)?;
    docker::clean_up_on_signals()?;
    let _cleanup = docker::Cleanup;
    Runner::new(options, &workspace)?.run()
}
