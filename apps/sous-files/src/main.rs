mod api;
mod config;
mod healthcheck;
mod store;
mod telemetry;

use std::{net::SocketAddr, process::ExitCode, time::Duration};

use anyhow::{Context, bail};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::watch,
    time::timeout,
};
use tracing::{error, info, warn};

use config::{Config, DatabaseConfig};
use store::Store;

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
    let config = Config::from_env()?;
    telemetry::init(config.log_filter);
    for name in config.unknown_variables {
        warn!(name, "ignoring an unknown configuration variable");
    }

    let result = run(
        config.listen_addr,
        &config.database,
        config.shutdown_timeout,
    )
    .await;
    if let Err(error) = &result {
        error!(error = format!("{error:#}"), "stopped by an error");
    }
    result
}

async fn run(
    listen_addr: SocketAddr,
    database: &DatabaseConfig,
    shutdown_timeout: Duration,
) -> anyhow::Result<()> {
    let store = Store::open(database)
        .await
        .context("cannot open the database")?;
    let listener = TcpListener::bind(listen_addr)
        .await
        .with_context(|| format!("cannot listen on {listen_addr}"))?;
    info!(address = %listener.local_addr()?, "listening");

    let (stop, stopping) = watch::channel(false);
    let mut server = tokio::spawn(
        axum::serve(listener, api::router(store.clone()))
            .with_graceful_shutdown(wait_for_stop(stopping))
            .into_future(),
    );

    tokio::select! {
        result = &mut server => {
            result??;
            bail!("the HTTP server stopped unexpectedly");
        }
        () = termination_signal() => {}
    }

    info!("stopping");
    stop.send_replace(true);
    let finish = async {
        server.await??;
        store.close().await;
        anyhow::Ok(())
    };
    match timeout(shutdown_timeout, finish).await {
        Ok(result) => result?,
        Err(_) => warn!("open requests did not finish in time"),
    }
    info!("stopped");
    Ok(())
}

async fn wait_for_stop(mut stopping: watch::Receiver<bool>) {
    // An error means the sender is gone, which also ends the process.
    let _ = stopping.wait_for(|is_stopping| *is_stopping).await;
}

async fn termination_signal() {
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler installs");
    let mut interrupt = signal(SignalKind::interrupt()).expect("SIGINT handler installs");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}
