mod access;
mod api;
mod auth;
mod backend;
mod codes;
mod config;
mod frame;
mod node;
mod outgoing;
mod protocol;
#[cfg(test)]
mod random;
mod rate;
mod server;
mod shard;
mod telemetry;
mod webhooks;
mod websocket;

use std::{ffi::OsStr, process::ExitCode};

use kitchen_config::listen_addr_from_env;
use tracing::{error, warn};

use config::{Config, PREFIX};

fn main() -> ExitCode {
    let command = std::env::args_os().nth(1);
    let result = match command.as_deref().map(OsStr::to_str) {
        None | Some(Some("serve")) => in_runtime(serve()),
        Some(Some("healthcheck")) => in_runtime(healthcheck()),
        // Not quoted: a misplaced container option can carry a secret.
        Some(_) => Err(anyhow::anyhow!(
            "unknown command, expected serve or healthcheck"
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sous-realtime: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn in_runtime(command: impl Future<Output = anyhow::Result<()>>) -> anyhow::Result<()> {
    // The environment can hold secrets. This keeps other processes of the user from reading it.
    #[cfg(target_os = "linux")]
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(command)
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
    let result = server::run(config, &telemetry).await;
    if let Err(error) = &result {
        error!(error = format!("{error:#}"), "stopped by an error");
    }
    telemetry.shutdown().await;
    result
}
