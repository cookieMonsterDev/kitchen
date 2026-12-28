//! Assembles the parts of a node, and stops them in order.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, bail};
use kitchen_http::termination_signal;
use rustix::{
    fs::Mode,
    process::{Resource, Rlimit, getrlimit, setrlimit, umask},
};
use tokio::{task::JoinSet, time::timeout};
use tracing::{info, warn};

use crate::{
    api::{self, ApiConfig},
    checks,
    config::{ApiKey, Config, Retention, Role, WebhookConfig},
    deletions, http, http_client,
    jobs::{self, Workspace},
    media,
    model::DeliveryScope,
    pruning,
    storage::{Bucket, Buckets},
    store::Store,
    telemetry::Telemetry,
    webhooks,
    worker::{LeaseKeeper, Shutdown},
};

/// Time to return leases after the configured shutdown time has run out.
const HAND_BACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Files a node may have open for the database, ffmpeg and everything else that is not a
/// connection or a transfer of a job.
const OTHER_FILES: usize = 1024;

/// Runs a node until `SIGTERM` or `SIGINT`.
pub async fn run(config: Config, telemetry: Telemetry) -> anyhow::Result<()> {
    // Handled from the start: as the first process of a container, the node would
    // otherwise ignore a signal that arrives while it waits for the database.
    let termination = termination_signal()?;
    allow_open_files(open_files(&config));
    // Other users of the machine must not read the database or a temporary file.
    umask(Mode::RWXG | Mode::RWXO);
    tokio::pin!(termination);
    let store = tokio::select! {
        store = Store::open(&config.database) => store.context("cannot open the database")?,
        () = &mut termination => {
            info!("stopped during startup");
            return Ok(());
        }
    };
    let listener = http::listen(config.listen_addr)
        .with_context(|| format!("cannot listen on {}", config.listen_addr))?;
    info!(address = %listener.local_addr()?, "listening");

    if config.role != Role::Api && !config.recipes.0.is_empty() {
        media::check_tools().await?;
    }
    let client = http_client::new()?;
    let buckets: Arc<Buckets> = Arc::new(
        config
            .buckets
            .into_iter()
            .map(|(alias, bucket)| (alias, Arc::new(Bucket::new(bucket, client.clone()))))
            .collect(),
    );
    report_missing_buckets(&store, &buckets).await;
    let deliveries = all_deliveries(&config.webhooks);
    report_missing_api_keys(&store, &config.api_keys, &deliveries).await;
    let recipes = Arc::new(config.recipes);
    let shutdown = Shutdown::default();
    let keeper = LeaseKeeper {
        store: store.clone(),
        duration: config.lease_duration,
        abort: shutdown.abort.clone(),
        outage_log: Arc::default(),
    };
    let api = ApiConfig {
        api_keys: config.api_keys,
        uploads: config.uploads,
        max_concurrent_requests: config.max_concurrent_requests,
        lease_duration: config.lease_duration,
        client: client.clone(),
        telemetry: telemetry.clone(),
        recipes: Arc::clone(&recipes),
    };

    let mut parts = JoinSet::new();
    // Whatever the role. See "Telemetry" in the design decisions.
    if let Some(metrics) = telemetry.queue_metrics(&store, buckets.keys(), deliveries) {
        parts.spawn(metrics.run(shutdown.stop.clone()));
    }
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
        parts.spawn(deletions::run(
            keeper.clone(),
            Arc::clone(&buckets),
            telemetry.clone(),
            shutdown.clone(),
        ));
        parts.spawn(webhooks::run(
            keeper.clone(),
            config.webhooks,
            client,
            telemetry.clone(),
            shutdown.clone(),
        ));
        if config.retention != Retention::default() {
            parts.spawn(pruning::run(
                keeper.clone(),
                config.retention,
                shutdown.clone(),
            ));
        }
        api::router(store.clone(), Arc::clone(&buckets), api)
    };
    parts.spawn(http::serve(listener, router, shutdown.clone()));

    tokio::select! {
        result = parts.join_next() => {
            result.transpose()?;
            bail!("a part of the node stopped unexpectedly");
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

/// The events that any webhook gets.
fn all_deliveries(webhooks: &[WebhookConfig]) -> DeliveryScope {
    let mut scopes = webhooks.iter().map(|webhook| &webhook.scope);
    if scopes.any(|scope| *scope == DeliveryScope::All) {
        return DeliveryScope::All;
    }
    let api_keys = webhooks.iter().flat_map(|webhook| webhook.scope.api_keys());
    DeliveryScope::ApiKeys(api_keys.cloned().collect())
}

/// Events of an API key that is not configured, such as a removed one, wait once webhooks are named.
/// Without named webhooks they go to the default one, which may not be where they belong.
async fn report_missing_api_keys(store: &Store, api_keys: &[ApiKey], deliveries: &DeliveryScope) {
    let pending = match store.pending_events_of_api_keys().await {
        Ok(pending) => pending,
        Err(error) => {
            warn!(%error, "cannot look for events of missing API keys");
            return;
        }
    };
    for (api_key, events) in pending {
        if api_keys.iter().any(|configured| configured.id == api_key) {
            continue;
        }
        if deliveries.includes(&api_key) {
            warn!(
                api_key,
                events, "events of an API key that is not configured go to the default webhook"
            );
        } else {
            warn!(
                api_key,
                events, "events wait for an API key that is not configured"
            );
        }
    }
}

/// Files the node may have open at the same time, when all clients are connected and all buckets
/// and webhooks hang.
fn open_files(config: &Config) -> u64 {
    let to_buckets =
        config.max_concurrent_requests as usize + config.buckets.len() * checks::CONCURRENCY;
    let jobs = jobs::open_files(&config.processing, config.buckets.len());
    let deletions = deletions::open_files(config.buckets.len());
    let deliveries: usize = config
        .webhooks
        .iter()
        .map(|webhook| webhook.max_concurrent_deliveries as usize)
        .sum();
    (http::MAX_CONNECTIONS + to_buckets + jobs + deletions + deliveries + OTHER_FILES) as u64
}

/// Raises the limit of the process, which on many systems is 1024. Clients could then take
/// all files, and leave none for the connections to buckets and webhooks.
fn allow_open_files(needed: u64) {
    let limit = getrlimit(Resource::Nofile);
    let is_enough = |current: Option<u64>| current.is_none_or(|current| current >= needed);
    if is_enough(limit.current) {
        return;
    }
    let raised = Rlimit {
        current: Some(limit.maximum.unwrap_or(needed).min(needed)),
        maximum: limit.maximum,
    };
    if setrlimit(Resource::Nofile, raised).is_err() || !is_enough(raised.current) {
        warn!(
            needed,
            "the limit of open files is too low for many clients and buckets"
        );
    }
}

async fn finish(parts: &mut JoinSet<()>) {
    while parts.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use kitchen_telemetry::testing::Logs;

    use super::*;
    use crate::{
        config::tests::{BUCKETS, WEBHOOKS, api_keys, load},
        store::testing::TestDatabase,
        testing::{NO_LIMITS, api_key, new_upload},
    };

    #[test]
    fn counts_the_files_of_jobs_that_store_products() {
        let files = |changes: &[(&str, &str)]| open_files(&load(changes).unwrap());
        let one_each = files(&[("IMAGE_JOBS", "1"), ("VIDEO_JOBS", "1")]);
        // Two jobs for each that runs ffmpeg store 8 products, with a file and a connection.
        let more = files(&[("IMAGE_JOBS", "3"), ("VIDEO_JOBS", "2")]);
        assert_eq!(more - one_each, 3 * 2 * 8 * 2);

        let buckets = BUCKETS.to_owned() + &BUCKETS.replace("photos", "videos");
        let two_buckets = files(&[
            ("BUCKETS", &buckets),
            ("IMAGE_JOBS", "1"),
            ("VIDEO_JOBS", "1"),
        ]);
        let checks = checks::CONCURRENCY as u64;
        let deletions = 16 * 8;
        assert_eq!(two_buckets - one_each, checks + deletions + 2 * 2 * 8 * 2);
    }

    #[test]
    fn counts_the_deliveries_and_files_of_all_webhooks() {
        let config = load(&[]).unwrap();
        assert_eq!(all_deliveries(&config.webhooks), DeliveryScope::All);
        let files_of_one = open_files(&config);

        let api_keys = api_keys(&[("a", Some("users")), ("b", None)]);
        let config = load(&[("API_KEYS", &api_keys), ("WEBHOOKS", WEBHOOKS)]).unwrap();
        let both = ["a", "b"].map(str::to_owned).into();
        assert_eq!(
            all_deliveries(&config.webhooks),
            DeliveryScope::ApiKeys(both)
        );
        assert_eq!(open_files(&config) - files_of_one, 128);
    }

    #[tokio::test]
    async fn warns_about_events_of_a_missing_api_key() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let upload = new_upload("a.png");
        let upload_id = upload.id.clone();
        store.create_upload(upload, NO_LIMITS).await.unwrap();
        store.delete(&upload_id).await;

        let others = DeliveryScope::ApiKeys(["other".to_owned()].into());
        let web = DeliveryScope::ApiKeys(["web".to_owned()].into());
        for (configured, deliveries, expected) in [
            ("other", others, Some("events wait for an API key")),
            (
                "other",
                DeliveryScope::All,
                Some("go to the default webhook"),
            ),
            ("web", web, None),
            ("web", DeliveryScope::All, None),
        ] {
            let (logs, _guards) = Logs::collect();
            report_missing_api_keys(&store, &[api_key(configured)], &deliveries).await;
            let lines = logs.lines();
            assert_eq!(lines.len(), usize::from(expected.is_some()), "{lines:?}");
            if let Some(expected) = expected {
                assert!(lines[0].contains(expected), "{lines:?}");
                assert!(lines[0].contains("web"), "{lines:?}");
            }
        }
    }

    #[test]
    fn raises_a_low_limit_of_open_files() {
        const NEEDED: u64 = 8192;
        let limit = getrlimit(Resource::Nofile);
        // Still enough for the tests that run at the same time.
        let low = Rlimit {
            current: Some(NEEDED - 1),
            ..limit
        };
        setrlimit(Resource::Nofile, low).unwrap();
        allow_open_files(NEEDED);
        let raised = getrlimit(Resource::Nofile).current;
        setrlimit(Resource::Nofile, limit).unwrap();
        assert_eq!(raised, Some(NEEDED));
    }
}
