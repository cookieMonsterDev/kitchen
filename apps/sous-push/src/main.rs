// Skeleton S1 (packages-phases.md): remove after Phase 5F.
#![allow(dead_code)]

mod api;
mod audience;
mod campaigns;
mod chores;
mod clears;
mod config;
mod crypto;
mod decision;
mod dispatch;
mod http;
mod import;
mod locks;
mod message;
mod model;
mod outage;
mod panics;
mod providers;
mod rate;
mod reason;
mod rich;
mod rules;
mod sealing;
mod server;
mod shutdown;
mod socket;
mod store;
mod story;
mod telemetry;
mod templates;
#[cfg(test)]
mod testing;
mod tracking;
mod transport;
mod webhooks;

use std::{ffi::OsStr, io, process::ExitCode};

use kitchen_config::listen_addr_from_env;
use tokio::runtime::Runtime;
use tracing::{error, warn};

use config::{Config, PREFIX};

fn main() -> ExitCode {
    panics::hide_texts();
    let mut arguments = std::env::args_os().skip(1);
    let command = arguments.next();
    let result = match command.as_deref().map(OsStr::to_str) {
        None | Some(Some("serve")) => in_runtime(serve()),
        Some(Some("healthcheck")) => in_runtime(healthcheck()),
        Some(Some("import")) => in_runtime(import::run(arguments)),
        // Not quoted: a misplaced container option can carry a secret.
        Some(_) => Err(anyhow::anyhow!(
            "unknown command, expected serve, healthcheck or import"
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sous-push: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn in_runtime(command: impl Future<Output = anyhow::Result<()>>) -> anyhow::Result<()> {
    // The environment can hold secrets. This keeps other processes of the user from reading it.
    #[cfg(target_os = "linux")]
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
    block_on(command)?
}

/// Does not wait for lookups of names. One can hang for a long time, and at the end of the command nobody
/// needs its result.
fn block_on<T>(command: impl Future<Output = T>) -> io::Result<T> {
    let runtime = Runtime::new()?;
    let result = runtime.block_on(command);
    runtime.shutdown_background();
    Ok(result)
}

/// Asks the running node whether it is alive.
async fn healthcheck() -> anyhow::Result<()> {
    kitchen_http::healthcheck(listen_addr_from_env(PREFIX)?).await
}

async fn serve() -> anyhow::Result<()> {
    let mut config = Config::from_env()?;
    let telemetry = telemetry::init(
        std::mem::take(&mut config.log_filter),
        config.telemetry.take(),
    )?;
    for name in &config.unknown_variables {
        warn!(name, "ignoring an unknown configuration variable");
    }

    let result = server::run(config, telemetry.clone()).await;
    if let Err(error) = &result {
        error!(error = format!("{error:#}"), "stopped by an error");
    }
    telemetry.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use tokio::{
        task::spawn_blocking,
        time::{Instant, sleep},
    };

    use super::*;

    #[test]
    fn a_lookup_that_hangs_does_not_delay_the_end() {
        const HANGS: Duration = Duration::from_secs(20);

        let started_at = Instant::now();
        block_on(async {
            spawn_blocking(|| thread::sleep(HANGS));
            sleep(Duration::from_millis(50)).await;
        })
        .unwrap();
        assert!(started_at.elapsed() < HANGS / 2);
    }
}
