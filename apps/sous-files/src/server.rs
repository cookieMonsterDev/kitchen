//! Assembles the parts of a node, and stops them in order.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, bail};
use reqwest::redirect::Policy;
use rustix::{
    fs::Mode,
    process::{Resource, Rlimit, getrlimit, setrlimit, umask},
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    task::JoinSet,
    time::timeout,
};
use tracing::{info, warn};

use crate::{
    api::{self, ApiConfig},
    checks,
    config::{Config, Role},
    http,
    jobs::{self, Workspace},
    media,
    storage::{Bucket, Buckets},
    store::Store,
    telemetry::Telemetry,
    webhooks,
    worker::{LeaseKeeper, Shutdown},
};

/// Time to return leases after the configured shutdown time has run out.
const HAND_BACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Files a node may have open: a connection of each client, and what it needs itself.
const OPEN_FILES: u64 = 2 * http::MAX_CONNECTIONS as u64;

/// Runs a node until `SIGTERM` or `SIGINT`.
pub async fn run(config: Config, telemetry: Telemetry) -> anyhow::Result<()> {
    // Handled from the start: as the first process of a container, the server would
    // otherwise ignore a signal that arrives while it waits for the database.
    let termination = termination_signal()?;
    allow_open_files();
    // Other users of the machine must not read the database or a temporary file.
    umask(Mode::RWXG | Mode::RWXO);
    tokio::pin!(termination);
    let store = tokio::select! {
        store = Store::open(&config.database_path) => store.context("cannot open the database")?,
        () = &mut termination => {
            info!("stopped during startup");
            return Ok(());
        }
    };
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen_addr))?;
    info!(address = %listener.local_addr()?, "listening");

    if config.role != Role::Api && !config.recipes.0.is_empty() {
        media::check_tools().await?;
    }
    let client = http_client()?;
    let buckets: Arc<Buckets> = Arc::new(
        config
            .buckets
            .into_iter()
            .map(|(alias, bucket)| (alias, Arc::new(Bucket::new(bucket, client.clone()))))
            .collect(),
    );
    report_missing_buckets(&store, &buckets).await;
    let recipes = Arc::new(config.recipes);
    let shutdown = Shutdown::default();
    let keeper = LeaseKeeper {
        store: store.clone(),
        duration: config.lease_duration,
        abort: shutdown.abort.clone(),
    };
    let api = ApiConfig {
        api_keys: config.api_keys,
        uploads: config.uploads,
        max_concurrent_requests: config.max_concurrent_requests,
        telemetry: telemetry.clone(),
        recipes: Arc::clone(&recipes),
    };

    let mut parts = JoinSet::new();
    if config.role != Role::Api {
        let workspace = Workspace::create(&config.temp_dir).with_context(|| {
            let directory = config.temp_dir.display();
            format!("cannot keep temporary files in {directory}")
        })?;
        parts.spawn(jobs::run(
            keeper.clone(),
            Arc::clone(&buckets),
            config.processing,
            workspace,
            telemetry.clone(),
            shutdown.clone(),
        ));
    }
    let router = if config.role == Role::Processing {
        api::health_router(store.clone())
    } else {
        parts.spawn(checks::run(
            keeper.clone(),
            Arc::clone(&buckets),
            recipes,
            config.uploads,
            telemetry.clone(),
            shutdown.clone(),
        ));
        parts.spawn(webhooks::run(
            keeper.clone(),
            config.webhook,
            client,
            telemetry.clone(),
            shutdown.clone(),
        ));
        api::router(store.clone(), Arc::clone(&buckets), api)
    };
    parts.spawn(http::serve(listener, router, shutdown.clone()));

    tokio::select! {
        result = parts.join_next() => {
            result.transpose()?;
            bail!("a part of the server stopped unexpectedly");
        }
        () = &mut termination => {}
    }

    info!("stopping");
    shutdown.stop.cancel();
    if timeout(config.shutdown_timeout, finish(&mut parts))
        .await
        .is_err()
    {
        warn!("handing unfinished work back");
        shutdown.abort.cancel();
        let _ = timeout(HAND_BACK_TIMEOUT, finish(&mut parts)).await;
    }
    let _ = timeout(HAND_BACK_TIMEOUT, store.close()).await;
    info!("stopped");
    Ok(())
}

/// Nothing finishes the uploads of a bucket that is not configured, such as a removed one.
async fn report_missing_buckets(store: &Store, buckets: &Buckets) {
    match store.unfinished_uploads().await {
        Ok(unfinished) => {
            for (bucket, uploads) in unfinished {
                if !buckets.contains_key(&bucket) {
                    warn!(
                        bucket,
                        uploads, "uploads wait for a bucket that is not configured"
                    );
                }
            }
        }
        Err(error) => warn!(%error, "cannot look for uploads of missing buckets"),
    }
}

/// Raises the limit of the process, which on many systems is 1024. Clients could then take
/// all files, and leave none for the connections to buckets and the webhook endpoint.
fn allow_open_files() {
    let limit = getrlimit(Resource::Nofile);
    let is_enough = |current: Option<u64>| current.is_none_or(|current| current >= OPEN_FILES);
    if is_enough(limit.current) {
        return;
    }
    let raised = Rlimit {
        current: Some(limit.maximum.unwrap_or(OPEN_FILES).min(OPEN_FILES)),
        maximum: limit.maximum,
    };
    if setrlimit(Resource::Nofile, raised).is_err() || !is_enough(raised.current) {
        warn!(
            needed = OPEN_FILES,
            "the limit of open files is too low for many clients"
        );
    }
}

/// The client for buckets and the webhook endpoint, which limit the time of their requests
/// themselves: a `read_timeout` would also cover all the time it takes to send a large file.
/// It follows no redirects: a signed request is only meant for the configured host.
fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .context("cannot create the HTTP client")
}

async fn finish(parts: &mut JoinSet<()>) {
    while parts.join_next().await.is_some() {}
}

/// Installs the signal handlers, and returns a future that waits for the first signal.
fn termination_signal() -> anyhow::Result<impl Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate()).context("cannot handle SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("cannot handle SIGINT")?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_a_low_limit_of_open_files() {
        let limit = getrlimit(Resource::Nofile);
        // Still enough for the tests that run at the same time.
        let low = Rlimit {
            current: Some(OPEN_FILES - 1),
            ..limit
        };
        setrlimit(Resource::Nofile, low).unwrap();
        allow_open_files();
        let raised = getrlimit(Resource::Nofile).current;
        setrlimit(Resource::Nofile, limit).unwrap();
        assert_eq!(raised, Some(OPEN_FILES));
    }
}
