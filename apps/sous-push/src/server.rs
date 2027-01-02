//! Assembles the parts of a node, and stops them in order.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, anyhow};
use kitchen_http::termination_signal;
use reqwest::Certificate;
use rustix::{
    fs::Mode,
    process::{Resource, Rlimit, getrlimit, setrlimit, umask},
};
use rustls_pki_types::CertificateDer;
use tokio::{
    sync::Notify,
    task::{JoinError, JoinSet},
    time::{MissedTickBehavior, interval, timeout},
};
use tokio_util::task::TaskTracker;
use tracing::{info, warn};

use crate::{
    api::{self, ApiConfig, Node, Room},
    campaigns::feeder::Feeder,
    chores,
    config::{Config, DatabaseConfig, Feature},
    dispatch::{Dispatcher, GIVE_BACK_TIME, Parts},
    http,
    model::{ProviderKind, now},
    outage::OutageLog,
    providers::Providers,
    rules::Rules,
    shutdown::Shutdown,
    socket::{self, MAX_DIRECT_CONNECTIONS, SocketRegistry},
    store::{Store, StoreOptions},
    telemetry::{Buffer, Metrics, Telemetry},
    transport::{self, Connector, SystemDns, TlsConfig},
    webhooks::{EventBuilder, Webhooks, handoff},
};

/// Time to give back what is left after the configured shutdown time has run out.
const GIVE_BACK_TIMEOUT: Duration = GIVE_BACK_TIME.saturating_add(Duration::from_secs(1));

const QUEUE_METRICS_INTERVAL: Duration = Duration::from_secs(30);

/// For the connections to push services of browsers and to webhooks, and for the database.
const OTHER_FILES: u64 = 2560;

/// Runs a node until `SIGTERM` or `SIGINT`.
pub async fn run(config: Config, telemetry: Telemetry) -> anyhow::Result<()> {
    // Handled from the start: as the first process of a container, the node would otherwise ignore a
    // signal that arrives while it waits for the database.
    run_until(termination_signal()?, config, telemetry).await
}

async fn run_until(
    termination: impl Future<Output = ()>,
    config: Config,
    telemetry: Telemetry,
) -> anyhow::Result<()> {
    tokio::pin!(termination);
    allow_open_files(open_files(&config));
    // Other users of the machine must not read the database.
    umask(Mode::RWXG | Mode::RWXO);
    let events = EventBuilder::new(&config.apps, &config.webhooks);
    let options = StoreOptions {
        lease_duration: config.lease_duration,
        events: events.clone(),
        metrics: telemetry.metrics(),
    };
    let store = tokio::select! {
        store = Store::open(&config.database, options) => store.context("cannot open the database")?,
        () = &mut termination => {
            info!("stopped during startup");
            return Ok(());
        }
    };
    let listener = http::listen(config.listen_addr)
        .with_context(|| format!("cannot listen on {}", config.listen_addr))?;
    info!(address = %listener.local_addr()?, "listening");

    let shutdown = Shutdown::default();
    let client = http_client(&config.extra_roots)?;
    let tls = TlsConfig::new(&config.extra_roots)?;
    let connector = Connector::new(tls, config.addresses.clone(), Arc::new(SystemDns));
    let providers = Providers::new(
        &config.apps,
        client.clone(),
        connector.clone(),
        telemetry.metrics(),
    );
    let providers = Arc::new(providers);
    let rules = Arc::new(Rules::new(&config.apps));
    let (event_sender, event_receiver) = handoff();
    let due_chores = Arc::new(Notify::new());
    let to_connections = shutdown.clone();
    let database_outages = Arc::new(OutageLog::new("the database"));
    let sockets = SocketRegistry::new(telemetry.metrics(), shutdown.clone());
    let sockets_for_connect = Arc::clone(&sockets);
    let dispatcher = Dispatcher::new(Parts {
        records: store.clone(),
        providers: Arc::clone(&providers),
        rules,
        connect: Box::new(move |work, target| {
            if target.key.provider == ProviderKind::Socket {
                sockets_for_connect.attach(work, target.key, to_connections.clone())
            } else {
                transport::connect(work, target, connector.clone(), to_connections.clone())
            }
        }),
        events,
        event_sender,
        chores: Arc::clone(&due_chores),
        metrics: telemetry.metrics(),
        database_outages: Arc::clone(&database_outages),
    });
    if config.apps.values().any(|app| app.is_on(Feature::Direct)) {
        let sockets_for_hook = Arc::clone(&sockets);
        dispatcher.set_offline_hook(Arc::new(move |app, user, device| {
            sockets_for_hook.wake_if_connected(app, user, device);
        }));
    }
    let extra_tasks = optional_tasks(&config);
    let body_memory = Room::for_bodies();
    let queue = Arc::new(store.clone());
    let webhooks = Webhooks::new(
        queue,
        config.webhooks,
        client,
        telemetry.metrics(),
        Arc::clone(&database_outages),
    );
    let feeder = Feeder::new(
        store.clone(),
        Arc::clone(&dispatcher),
        config.apps.clone(),
        dispatcher.campaigns_notify(),
        Arc::clone(&database_outages),
    );
    let node_tasks = TaskTracker::new();
    let router = api::router(ApiConfig {
        node: Node {
            store: store.clone(),
            dispatcher: Arc::clone(&dispatcher),
            providers: Arc::clone(&providers),
            sockets: Arc::clone(&sockets),
            metrics: telemetry.metrics(),
            database_outages: Arc::clone(&database_outages),
            full_at: Arc::default(),
            tasks: node_tasks.clone(),
            shutdown: shutdown.clone(),
        },
        apps: config.apps,
        api_keys: config.api_keys,
        addresses: config.addresses,
        retention: config.retention,
        max_concurrent_requests: config.max_concurrent_requests,
        body_memory: Arc::clone(&body_memory),
        telemetry: telemetry.clone(),
    });

    // The others can record and give back only while the lease is held, so this part ends last.
    let lease_shutdown = Shutdown::default();
    let lease = tokio::spawn({
        let (store, shutdown) = (store.clone(), lease_shutdown.clone());
        async move { store.keep_lease(shutdown).await }
    });
    let mut parts = JoinSet::new();
    parts.spawn(providers.run(shutdown.clone()));
    parts.spawn(Arc::clone(&dispatcher).run(shutdown.clone()));
    parts.spawn(feeder.run(shutdown.clone()));
    parts.spawn(webhooks.run(event_receiver, shutdown.clone()));
    let retention = config.retention;
    parts.spawn(chores::run(
        store.clone(),
        retention,
        due_chores,
        shutdown.clone(),
    ));
    parts.spawn(record_queues(
        store.clone(),
        body_memory,
        telemetry.metrics(),
        shutdown.clone(),
    ));
    for task in extra_tasks {
        match task {
            "direct_socket_poll" => {
                parts.spawn(socket::poll_cross_node(
                    Arc::clone(&sockets),
                    store.clone(),
                    Arc::clone(&dispatcher),
                    Arc::clone(&database_outages),
                    shutdown.clone(),
                ));
            }
            _ => unreachable!("unknown optional background task {task}"),
        }
    }
    parts.spawn(http::serve(listener, router, shutdown.clone()));

    // What this node holds is given back even when a part of it failed.
    let result = tokio::select! {
        ended = parts.join_next() => Err(end_of_part(ended)),
        () = &mut termination => Ok(()),
    };

    info!("stopping");
    shutdown.stop.cancel();
    let stop_all = async {
        tokio::join!(finish(&mut parts), sockets.wait_closed());
        node_tasks.close();
        node_tasks.wait().await;
    };
    if timeout(config.shutdown_timeout, stop_all).await.is_err() {
        warn!("giving unfinished work back");
        shutdown.abort.cancel();
        let drain_abort = async {
            tokio::join!(finish(&mut parts), sockets.wait_closed());
            node_tasks.close();
            node_tasks.wait().await;
        };
        let _ = timeout(GIVE_BACK_TIMEOUT, drain_abort).await;
    }
    lease_shutdown.stop.cancel();
    lease_shutdown.abort.cancel();
    let leave = async {
        let _ = lease.await;
        if let Err(error) = store.leave().await {
            warn!(%error, "cannot leave, so other nodes wait for the end of the lease");
        }
        store.close().await;
    };
    let _ = timeout(GIVE_BACK_TIMEOUT, leave).await;
    info!("stopped");
    result
}

/// The error of a task would quote the text of its panic.
fn end_of_part(ended: Option<Result<(), JoinError>>) -> anyhow::Error {
    match ended {
        Some(Err(_)) => anyhow!("a part of the node failed because of a mistake"),
        _ => anyhow!("a part of the node stopped unexpectedly"),
    }
}

/// How much waits in the tables is a question to the database, so it is asked only now and then.
async fn record_queues(store: Store, body_memory: Arc<Room>, metrics: Metrics, shutdown: Shutdown) {
    let mut ticks = interval(QUEUE_METRICS_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let record = async {
        loop {
            ticks.tick().await;
            metrics.memory(Buffer::Requests, body_memory.used());
            // The parts that need the database log an outage.
            let queues = store.queues().await.unwrap_or_default();
            for state in queues {
                let late = state.oldest_due.map_or(0, |due_at| now() - due_at);
                let oldest = Duration::from_millis(late.try_into().unwrap_or_default());
                metrics.queue(state.queue, state.lane, state.size, oldest);
            }
        }
    };
    shutdown.stop.run_until_cancelled(record).await;
}

/// Optional background tasks started for this configuration. Optional features that are off start
/// none.
fn optional_tasks(config: &Config) -> Vec<&'static str> {
    let mut tasks = Vec::new();
    let is_postgres = matches!(config.database, DatabaseConfig::Postgres(_));
    let has_direct = config.apps.values().any(|app| app.is_on(Feature::Direct));
    if is_postgres && has_direct {
        tasks.push("direct_socket_poll");
    }
    tasks
}

/// Files the node may have open at the same time, when all clients are connected and all providers are
/// busy.
fn open_files(config: &Config) -> u64 {
    let to_providers = config.apps.values().map(|app| {
        // The sandbox of Apple has connections of its own.
        let apns = app
            .apns
            .as_ref()
            .map_or(0, |apns| 2 * u64::from(apns.max_connections.get()));
        let fcm = app
            .fcm
            .as_ref()
            .map_or(0, |fcm| u64::from(fcm.max_connections.get()));
        let hms = app
            .hms
            .as_ref()
            .map_or(0, |hms| u64::from(hms.max_connections.get()));
        let harmonyos = app
            .harmonyos
            .as_ref()
            .map_or(0, |config| u64::from(config.max_connections.get()));
        let ubuntu_touch = app
            .ubuntu_touch
            .as_ref()
            .map_or(0, |config| u64::from(config.max_connections.get()));
        let wns = app
            .wns
            .as_ref()
            .map_or(0, |wns| u64::from(wns.max_connections.get()));
        apns + fcm + hms + harmonyos + ubuntu_touch + wns
    });
    let direct_sockets = if config.apps.values().any(|app| app.is_on(Feature::Direct)) {
        MAX_DIRECT_CONNECTIONS as u64
    } else {
        0
    };
    http::MAX_CONNECTIONS as u64 + direct_sockets + to_providers.sum::<u64>() + OTHER_FILES
}

/// Raises the limit of the process, which on many systems is 1024. Clients could then take all files,
/// and leave none for the connections to providers.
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
            "the limit of open files is too low for many clients and providers"
        );
    }
}

async fn finish(parts: &mut JoinSet<()>) {
    while parts.join_next().await.is_some() {}
}

/// For webhooks and access tokens. Each sender limits the time of its requests itself.
fn http_client(extra_roots: &[CertificateDer<'static>]) -> anyhow::Result<reqwest::Client> {
    let roots = extra_roots
        .iter()
        .map(|root| Certificate::from_der(root))
        .collect::<Result<Vec<_>, _>>()
        .context("cannot read the extra certificates")?;
    kitchen_http::client()
        .connect_timeout(Duration::from_secs(5))
        .http1_only()
        .tls_certs_merge(roots)
        .build()
        .context("cannot create the HTTP client")
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, path::Path};

    use kitchen_telemetry::testing::Logs;
    use reqwest::{RequestBuilder, StatusCode};
    use serde_json::{Value, json};
    use tokio::{sync::oneshot, time::sleep};

    use super::*;
    use crate::config::{App, testing::SECRET};

    const SOON: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn the_error_of_a_part_does_not_quote_its_panic() {
        let mut parts = JoinSet::<()>::new();
        parts.spawn(async { panic!("{SECRET}") });
        let error = format!("{:#}", end_of_part(parts.join_next().await));
        assert!(error.contains("because of a mistake"), "{error}");
        assert!(!error.contains(SECRET), "{error}");
    }

    /// Its app has no providers, so nothing here can reach a real one.
    fn config(directory: &Path) -> Config {
        let mut config = Config::for_tests(&directory.join("push.db"));
        config.apps.retain(|name, _| &**name == "bare");
        config
    }

    /// Runs a node, and stops it after `requests`, which get its URL.
    async fn run_during<T>(
        config: Config,
        logs: &Logs,
        requests: impl AsyncFnOnce(String) -> T,
    ) -> T {
        let (stop, stopped) = oneshot::channel();
        let termination = async { _ = stopped.await };
        let node = run_until(termination, config, Telemetry::default());
        let requests = async {
            let address = loop {
                let lines = logs.lines();
                let line = lines.iter().find_map(|line| line.split_once("address="));
                if let Some((_, address)) = line {
                    break address.trim().to_owned();
                }
                sleep(Duration::from_millis(5)).await;
            };
            let result = requests(format!("http://{address}")).await;
            stop.send(()).unwrap();
            result
        };
        let both = async { tokio::join!(node, requests) };
        let (node, result) = timeout(SOON, both).await.unwrap();
        node.unwrap();
        let lines = logs.lines();
        assert!(lines.last().unwrap().contains("stopped"), "{lines:?}");
        assert!(
            !lines.iter().any(|line| line.contains("hunter2")),
            "{lines:?}"
        );
        result
    }

    async fn answer(request: RequestBuilder) -> (StatusCode, Value) {
        let answer = request.bearer_auth(SECRET).send().await.unwrap();
        let status = answer.status();
        (status, answer.json().await.unwrap_or_default())
    }

    #[tokio::test]
    async fn what_a_node_accepted_is_there_after_a_restart() {
        const PATH: &str = "/v1/apps/bare/messages";
        let (logs, _guards) = Logs::collect();
        let directory = tempfile::tempdir().unwrap();
        let client = http_client(&[]).unwrap();
        let send = async |url: String| {
            let (status, _) = answer(client.get(format!("{url}/health/ready"))).await;
            assert_eq!(status, StatusCode::OK);
            let message = json!({ "to": { "user": "ann" }, "title": "hunter2" });
            let (status, sent) = answer(client.post(url + PATH).json(&message)).await;
            assert_eq!(status, StatusCode::ACCEPTED);
            sent["id"].as_str().unwrap().to_owned()
        };
        let id = run_during(config(directory.path()), &logs, send).await;

        let read = async |url: String| {
            loop {
                let path = format!("{url}{PATH}/{id}");
                let (status, message) = answer(client.get(path)).await;
                assert_eq!(status, StatusCode::OK);
                if message["finished_at"] != Value::Null {
                    break message;
                }
                sleep(Duration::from_millis(20)).await;
            }
        };
        let message = run_during(config(directory.path()), &logs, read).await;
        assert_eq!(message["reason"]["code"], "no_device");
    }

    #[tokio::test]
    async fn stops_while_it_starts() {
        let (logs, _guards) = Logs::collect();
        let directory = tempfile::tempdir().unwrap();
        let node = run_until(async {}, config(directory.path()), Telemetry::default());
        timeout(SOON, node).await.unwrap().unwrap();
        let lines = logs.lines();
        assert!(lines[0].contains("stopped during startup"), "{lines:?}");
    }

    #[test]
    fn counts_the_connections_to_all_providers() {
        let mut config = Config::for_tests("/unused".as_ref());
        let files = open_files(&config);
        config.apps.remove("shop");
        // 8 to Apple and 8 to its sandbox, and 16 to Google.
        assert_eq!(files - open_files(&config), 32);
    }

    #[test]
    fn counts_more_connections_than_a_number_of_32_bits_has() {
        let mut config = Config::for_tests("/unused".as_ref());
        let mut app = App::for_tests("shop");
        app.apns.as_mut().unwrap().max_connections = NonZeroU32::MAX;
        config.apps.insert("shop".into(), app.into());
        assert!(open_files(&config) > 2 * u64::from(u32::MAX));
    }

    #[test]
    fn raises_a_low_limit_of_open_files() {
        let limit = getrlimit(Resource::Nofile);
        // The system may not allow more. One less is still enough for the tests that run at the same
        // time.
        let needed = limit.maximum.unwrap_or(u64::MAX).min(8192);
        let low = Rlimit {
            current: Some(needed - 1),
            ..limit
        };
        setrlimit(Resource::Nofile, low).unwrap();
        allow_open_files(needed);
        let raised = getrlimit(Resource::Nofile).current;
        setrlimit(Resource::Nofile, limit).unwrap();
        assert_eq!(raised, Some(needed));
    }

    #[test]
    fn no_optional_tasks_when_all_optional_features_are_off() {
        let sqlite_off = Config::for_tests("/unused".as_ref());
        assert!(optional_tasks(&sqlite_off).is_empty());

        let mut pg_off = Config::for_tests("/unused".as_ref());
        pg_off.database = DatabaseConfig::Postgres(kitchen_config::Secret::new(
            "postgres://postgres:pw@127.0.0.1/test",
        ));
        assert!(optional_tasks(&pg_off).is_empty());
    }

    #[test]
    fn direct_socket_poll_runs_only_on_postgres_with_direct_enabled() {
        let mut config = Config::for_tests("/unused".as_ref());
        let mut shop = App::for_tests("shop");
        shop.direct = Some(crate::config::DirectConfig {
            ping: Duration::from_secs(60),
        });
        config.apps.insert("shop".into(), shop.into());
        // SQLite is single-node, so no cross-node polling task runs even when `direct` is on.
        assert!(optional_tasks(&config).is_empty());

        // On PostgreSQL with `direct` enabled, only the cross-node poller is registered.
        config.database = DatabaseConfig::Postgres(kitchen_config::Secret::new(
            "postgres://postgres:pw@127.0.0.1/test",
        ));
        assert_eq!(optional_tasks(&config), vec!["direct_socket_poll"]);
    }
}
