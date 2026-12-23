mod api;
mod checks;
mod config;
mod content_type;
mod healthcheck;
mod http;
mod model;
mod rate;
mod server;
mod storage;
mod store;
mod telemetry;
#[cfg(test)]
mod testing;
mod webhooks;
mod worker;

use std::process::ExitCode;

use tracing::{error, warn};

use config::Config;

#[tokio::main]
async fn main() -> ExitCode {
    let command = std::env::args().nth(1);
    let result = match command.as_deref() {
        None | Some("serve") => serve().await,
        Some("healthcheck") => healthcheck::run().await,
        // Not quoted: a misplaced container option can carry a secret.
        Some(_) => Err(anyhow::anyhow!(
            "unknown command, expected serve or healthcheck"
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sous-files: {error:#}");
            ExitCode::FAILURE
        }
    }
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
