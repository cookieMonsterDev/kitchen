//! Starts the shards of a node, and stops them.

use std::{future::pending, io, net::SocketAddr, sync::Arc, thread};

use anyhow::{Context, bail};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::TcpListener,
    runtime::{Builder, LocalOptions},
    signal::unix::{SignalKind, signal},
    sync::oneshot,
    task::{JoinError, JoinSet},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    api::Api,
    auth::Auth,
    backend::Backend,
    config::Config,
    node::{Node, NodeConfig, ShardIndex},
    shard,
    telemetry::Telemetry,
    webhooks::Webhooks,
};

/// Clients that may wait to be accepted. The system may allow fewer.
const BACKLOG: i32 = 4096;

/// Runs a node until `SIGTERM` or `SIGINT`.
pub async fn run(config: Config, telemetry: &Telemetry) -> anyhow::Result<()> {
    let termination = termination_signal()?;
    allow_open_files();
    let workers = config.workers.get();
    let listeners = listen(config.listen_addr, workers)
        .with_context(|| format!("cannot listen on {}", config.listen_addr))?;
    let node_config = NodeConfig {
        name: config.node_name,
        namespaces: config.namespaces,
        allow_anonymous: config.allow_anonymous,
        allowed_origins: config.allowed_origins,
        personal_namespace: config.personal_namespace,
        statuses: config.statuses,
        redis: config.redis,
        timeouts: config.timeouts,
        limits: config.limits,
    };
    let auth = Auth::new(config.tokens)?;
    let backend = Backend::new(config.backend, telemetry)?;
    let webhooks = config
        .webhook
        .map(|settings| Webhooks::new(settings, telemetry.clone()));
    let webhooks = webhooks.transpose()?;
    let (node, inboxes) = Node::new(node_config, auth, backend, webhooks, workers);
    let node = Arc::new(node);
    telemetry.observe(&node);
    let api = Api::new(Arc::clone(&node), config.api_keys, telemetry);
    let mut tasks = JoinSet::new();
    let cleaned = Arc::clone(&node);
    tasks.spawn(async move { cleaned.clean_up().await });
    let feeding = Arc::clone(&node);
    tasks.spawn(async move { feeding.run_feeds().await });
    let sharing = Arc::clone(&node);
    tasks.spawn(async move { sharing.run_redis().await });
    let telling = Arc::clone(&node);
    tasks.spawn(async move { telling.run_webhooks().await });
    let stop = CancellationToken::new();
    let mut shards = JoinSet::new();
    for (index, (listener, inbox)) in (0..).zip(listeners.into_iter().zip(inboxes)) {
        let (node, api, stop) = (Arc::clone(&node), api.clone(), stop.clone());
        let (ended, end) = oneshot::channel();
        shards.spawn(end);
        let run = move || {
            stay_on_own_cpu(index, workers);
            let runtime = Builder::new_current_thread()
                .enable_all()
                .build_local(LocalOptions::default())?;
            runtime.block_on(async {
                let listener = TcpListener::from_std(listener)?;
                shard::run(node, index, inbox, listener, api, stop).await
            })
        };
        thread::Builder::new()
            .name(format!("shard-{index}"))
            .spawn(move || ended.send(run()))
            .context("cannot start a shard")?;
    }
    info!(address = %config.listen_addr, workers, "listening");

    tokio::select! {
        Some(result) = shards.join_next() => bail!("a shard stopped unexpectedly: {result:?}"),
        error = first_panic(&mut tasks) => bail!("a part of the node stopped unexpectedly: {error}"),
        () = termination => {}
    }
    info!("stopping");
    stop.cancel();
    if timeout(node.config.timeouts.shutdown, shards.join_all())
        .await
        .is_err()
    {
        warn!("some clients did not leave in time");
    }
    node.finish().await;
    info!("stopped");
    Ok(())
}

/// Waits until one of the tasks panics. One that has nothing to do on this node just ends.
async fn first_panic(tasks: &mut JoinSet<()>) -> JoinError {
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            return error;
        }
    }
    pending().await
}

/// Keeps the thread of a shard on a CPU, if there are as many shards as CPUs that the process may
/// use.
///
/// Linux likes to move a thread to the CPU of the one that wakes it. Shards wake each other all
/// the time, and one would then wait while another CPU has nothing to do.
#[cfg(target_os = "linux")]
fn stay_on_own_cpu(shard: ShardIndex, shards: usize) {
    use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};

    let Ok(allowed) = sched_getaffinity(None) else {
        return;
    };
    let mut cpus = (0..CpuSet::MAX_CPU).filter(|cpu| allowed.is_set(*cpu));
    if allowed.count() as usize != shards {
        return;
    }
    if let Some(cpu) = cpus.nth(shard.into()) {
        let mut own = CpuSet::new();
        own.set(cpu);
        if let Err(error) = sched_setaffinity(None, &own) {
            warn!(%error, cpu, "cannot keep a shard on its CPU");
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn stay_on_own_cpu(_shard: ShardIndex, _shards: usize) {}

/// Opens the address once for each shard. Linux spreads new connections over the listeners.
fn listen(address: SocketAddr, shards: usize) -> io::Result<Vec<std::net::TcpListener>> {
    // Shared ports would let a second server start on the same address and take half of the
    // clients. An ordinary socket finds out whether the address is taken.
    let first = bind(address, false)?;
    if cfg!(target_os = "linux") {
        let address = first.local_addr()?.as_socket().unwrap_or(address);
        drop(first);
        let listeners = (0..shards).map(|_| {
            let socket = bind(address, true)?;
            socket.listen(BACKLOG)?;
            Ok(socket.into())
        });
        return listeners.collect();
    }
    first.listen(BACKLOG)?;
    let first = std::net::TcpListener::from(first);
    (0..shards).map(|_| first.try_clone()).collect()
}

fn bind(address: SocketAddr, is_shared: bool) -> io::Result<Socket> {
    let domain = Domain::for_address(address);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(is_shared)?;
    // Accepted connections inherit it.
    socket.set_tcp_nodelay(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    Ok(socket)
}

/// Raises the limit of the process, which on many systems is 1024, to what the system allows.
/// Each client needs an open file.
fn allow_open_files() {
    let limit = getrlimit(Resource::Nofile);
    let raised = Rlimit {
        current: limit.maximum,
        maximum: limit.maximum,
    };
    if limit.current != limit.maximum && setrlimit(Resource::Nofile, raised).is_err() {
        warn!("cannot raise the limit of open files, which limits the number of clients");
    }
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
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn notices_a_panic_and_nothing_else() {
        let mut tasks = JoinSet::new();
        tasks.spawn(async {});
        let hour = Duration::from_hours(1);
        assert!(timeout(hour, first_panic(&mut tasks)).await.is_err());
        tasks.spawn(async {});
        tasks.spawn(pending());
        tasks.spawn(async { panic!("expected by a test") });
        assert!(first_panic(&mut tasks).await.is_panic());
    }
}
