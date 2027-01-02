//! Loads a running server, and prints what it measured as JSON. The [comparison](../compare/main.rs)
//! runs it in a container.
//!
//! ```sh
//! load prepare --target sous-push --server server:8080 --control simulator:8081 --devices 100000
//! load run --target sous-push --server server:8080 --control simulator:8081 --rate 10000
//! load campaign --server server:8080 --control simulator:8081
//! ```
//!
//! `prepare` registers the devices with sous-push and checks nothing else. `run` sends messages to
//! them, and waits until the simulated providers have seen all. `campaign` sends one campaign to all
//! devices with urgent messages next to it, and says which of its aims it missed.
//!
//! | Option | Meaning |
//! | --- | --- |
//! | `--target` | `sous-push`, `gorush` or `gorush-grpc` |
//! | `--server`, `--control` | Where the server and the control API of the simulator listen |
//! | `--app bench` | The app in the configuration of sous-push |
//! | `--provider apns` | `apns`, `fcm` or `web-push` |
//! | `--devices 1000000` | How many devices there are. Each belongs to a user of its own |
//! | `--connections 64` | Connections to the server, each with one request at a time |
//! | `--messages 1` | Messages in a request |
//! | `--recipients 1` | Recipients of a message |
//! | `--rate 10000` | Deliveries for each second. Without it, the generator sends as fast as the server takes them |
//! | `--total 600000` | Deliveries of the measured part |
//! | `--warm-up 50000` | Deliveries before it, which count for nothing |
//! | `--window 16000` | Without `--rate`: how many deliveries may be on their way |
//! | `--urgent-rate 20` | Also sends so many urgent messages for each second. 100 with `campaign` |
//! | `--speed 600000` | Devices for each minute of the campaign. This number is the default with `fcm` |
//! | `--keys` | Gives each request an `Idempotency-Key` |
//! | `--behaviour <JSON>` | How the simulator behaves from the start |
//! | `--later 30=<JSON>` | How it behaves from so many seconds after the start of the measured part |
//! | `--cgroup server=<directory>` | Measures the CPU time and memory of `server`, `database` or `simulator` |
//!
//! With `--rate`, each request is due at a fixed time, and all latencies count from then, also when
//! the generator or the server is late. A timer can be late by one millisecond, which is in the
//! latencies too.

// `cargo test` and Clippy also build this with `test` set, but without the tests themselves.
// `unit_tests.rs` runs them.
#![cfg_attr(test, allow(dead_code, unused_imports))]

mod campaign;
mod client;
mod devices;
mod options;
mod prepare;
mod protobuf;
mod run;
mod simulator;
mod target;
mod usage;

use options::{Command, Options};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Cargo adds `--bench`.
    let arguments = std::env::args().skip(1).filter(|name| name != "--bench");
    let options = Options::from_arguments(arguments)?;
    match options.command {
        Command::Prepare => prepare::register_devices(&options).await,
        Command::Run => {
            println!("{:#}", run::run(options).await?);
            Ok(())
        }
        Command::Campaign => {
            println!("{:#}", campaign::run(options).await?);
            Ok(())
        }
    }
}
