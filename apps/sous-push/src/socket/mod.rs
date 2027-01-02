//! Registry of open direct WebSocket connections on this node, its [`Work`] target worker, and
//! PostgreSQL cross-node polling for waiting `device_offline` deliveries.

pub mod connection;
pub mod protocol;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{
            AtomicBool, AtomicU64, AtomicUsize,
            Ordering::{AcqRel, Acquire, Relaxed},
        },
    },
    time::Duration,
};

use axum::extract::ws::WebSocket;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    time::{MissedTickBehavior, interval, sleep},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    dispatch::{Delivery, Dispatcher, TargetWork},
    locks::lock,
    model::{AppName, Lane},
    outage::OutageLog,
    providers::TargetKey,
    shutdown::Shutdown,
    store::Store,
    telemetry::Metrics,
    transport::{SendError, TargetHandle, Work},
};
use connection::{
    ConnectionOptions, DeliveryOutcome, OUTBOUND_CAPACITY, Outbound, drive_connection,
};
use protocol::{accepted_answer, offline_answer};

/// Maximum concurrent direct WebSocket connections allowed on a single node.
pub const MAX_DIRECT_CONNECTIONS: usize = 10_000;

/// Maximum deliveries pulled from [`TargetWork`] per turn by the socket target worker.
const TAKE_BATCH: usize = 512;

/// Capacity reserved for urgent deliveries when taking from [`TargetWork`].
const URGENT_RESERVE: usize = 64;

/// Maximum waiting rows claimed in one batch when waking a device or polling across nodes.
const CLAIM_BATCH: usize = 200;

/// Fallback pause while waiting for claimed offline deliveries to drain through the socket
/// (e.g. if all claimed rows expired or were skipped before reaching the connection).
const WAKE_DRAIN_FALLBACK: Duration = Duration::from_millis(250);

/// Cross-node PostgreSQL polling interval while this node holds open direct sockets.
const CROSS_NODE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Unique identifier for one device's direct WebSocket connection.
pub type SocketKey = (AppName, Box<str>, Box<str>);

/// Holds all open direct WebSocket connections on this node.
pub struct SocketRegistry {
    state: Mutex<RegistryState>,
    next_id: AtomicU64,
    total_open: AtomicUsize,
    any_open: Notify,
    admission: Arc<Semaphore>,
    tasks: TaskTracker,
    metrics: Metrics,
    shutdown: Shutdown,
}

#[derive(Default)]
struct RegistryState {
    connections: HashMap<SocketKey, ConnectionSlot>,
    per_app: HashMap<AppName, usize>,
    in_flight_per_app: HashMap<AppName, usize>,
    handles: HashMap<AppName, TargetHandle>,
}

struct ConnectionSlot {
    id: u64,
    tx: mpsc::Sender<Outbound>,
    cancel: CancellationToken,
    was_replaced: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

impl SocketRegistry {
    pub fn new(metrics: Metrics, shutdown: Shutdown) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            next_id: AtomicU64::new(1),
            total_open: AtomicUsize::new(0),
            any_open: Notify::new(),
            admission: Arc::new(Semaphore::new(MAX_DIRECT_CONNECTIONS)),
            tasks: TaskTracker::new(),
            metrics,
            shutdown,
        })
    }

    /// Reserves an admission slot for one incoming WebSocket upgrade, or returns `None` when the
    /// node has reached [`MAX_DIRECT_CONNECTIONS`].
    pub fn try_reserve(&self) -> Option<OwnedSemaphorePermit> {
        if self.shutdown.stop.is_cancelled() {
            return None;
        }
        Arc::clone(&self.admission).try_acquire_owned().ok()
    }

    /// Number of open direct WebSocket connections currently held by this node.
    pub fn open_count(&self) -> usize {
        self.total_open.load(Acquire)
    }

    /// Whether `(app, user, device)` currently has an open direct WebSocket on this node.
    pub fn is_connected(&self, app: &AppName, user: &str, device: &str) -> bool {
        if self.open_count() == 0 {
            return false;
        }
        let state = lock(&self.state);
        state
            .connections
            .contains_key(&(app.clone(), Box::from(user), Box::from(device)))
    }

    /// Registers a connection in memory, cleanly cancelling any previous connection for the same
    /// `(app, user, device)`. Returns the unique ID assigned to this connection.
    pub fn register(
        &self,
        key: SocketKey,
        tx: mpsc::Sender<Outbound>,
        cancel: CancellationToken,
        was_replaced: Arc<AtomicBool>,
        wake: Arc<Notify>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Relaxed);
        let app = key.0.clone();
        let mut state = lock(&self.state);
        let previous = state.connections.insert(
            key,
            ConnectionSlot {
                id,
                tx,
                cancel,
                was_replaced,
                wake,
            },
        );
        let count = if previous.is_none() {
            let entry = state.per_app.entry(app.clone()).or_insert(0);
            *entry += 1;
            let prev_total = self.total_open.fetch_add(1, AcqRel);
            if prev_total == 0 {
                self.any_open.notify_waiters();
            }
            *entry
        } else {
            *state.per_app.get(&app).unwrap_or(&1)
        };
        let in_flight = *state.in_flight_per_app.get(&app).unwrap_or(&0);
        let handle = state.handles.get(&app).cloned();
        drop(state);

        if let Some(previous) = previous {
            previous.was_replaced.store(true, Relaxed);
            previous.cancel.cancel();
        }
        self.metrics.socket_connections(&app, count as u64);
        if let Some(handle) = handle {
            handle.set_state(count, in_flight);
        }
        id
    }

    /// Unregisters `key` only if it still refers to `id`. Returns `true` if this connection was
    /// removed (and therefore owns cleaning up `socket_connections`), or `false` if a newer
    /// connection has already replaced it.
    pub fn unregister(&self, key: &SocketKey, id: u64) -> bool {
        let mut state = lock(&self.state);
        let is_current = state.connections.get(key).is_some_and(|slot| slot.id == id);
        if !is_current {
            return false;
        }
        state.connections.remove(key);
        let app = &key.0;
        let count = match state.per_app.get_mut(app) {
            Some(entry) => {
                *entry = entry.saturating_sub(1);
                *entry
            }
            None => 0,
        };
        self.total_open.fetch_sub(1, AcqRel);
        let in_flight = *state.in_flight_per_app.get(app).unwrap_or(&0);
        let handle = state.handles.get(app).cloned();
        drop(state);

        self.metrics.socket_connections(app, count as u64);
        if let Some(handle) = handle {
            handle.set_state(count, in_flight);
        }
        true
    }

    /// Looks up the active sender for `(app, user, device)`.
    fn lookup(&self, app: &AppName, user: &str, device: &str) -> Option<mpsc::Sender<Outbound>> {
        if self.open_count() == 0 {
            return None;
        }
        let state = lock(&self.state);
        let slot = state
            .connections
            .get(&(app.clone(), Box::from(user), Box::from(device)))?;
        Some(slot.tx.clone())
    }

    fn set_in_flight(&self, app: &AppName, in_flight: usize) {
        let mut state = lock(&self.state);
        state.in_flight_per_app.insert(app.clone(), in_flight);
        let count = *state.per_app.get(app).unwrap_or(&0);
        let handle = state.handles.get(app).cloned();
        drop(state);
        if let Some(handle) = handle {
            handle.set_state(count, in_flight);
        }
    }

    /// Attaches the registry as the connection target for `(app, ProviderKind::Socket)` inside the
    /// dispatcher. Pulls jobs from [`TargetWork`], forwards frames to live sockets, or parks
    /// offline devices as `device_offline`.
    pub fn attach(
        self: &Arc<Self>,
        work: Arc<TargetWork>,
        key: TargetKey,
        shutdown: Shutdown,
    ) -> TargetHandle {
        let handle = TargetHandle::default();
        let app = key.app.clone();
        {
            let mut state = lock(&self.state);
            let count = *state.per_app.get(&app).unwrap_or(&0);
            handle.set_state(count, 0);
            state.handles.insert(app.clone(), handle.clone());
        }
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            run_target(registry, work, app, shutdown).await;
        });
        handle
    }

    /// Spawns and tracks a live WebSocket connection task after HTTP upgrade.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_connection(
        self: &Arc<Self>,
        socket: WebSocket,
        key: SocketKey,
        options: ConnectionOptions,
        permit: OwnedSemaphorePermit,
        store: Store,
        dispatcher: Arc<Dispatcher<Store>>,
        outages: Arc<OutageLog>,
    ) {
        let registry = Arc::clone(self);
        self.tasks.spawn(async move {
            let _permit = permit;
            if registry.shutdown.stop.is_cancelled() {
                return;
            }
            let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
            let cancel = CancellationToken::new();
            let was_replaced = Arc::new(AtomicBool::new(false));
            let wake = Arc::new(Notify::new());
            let drained = Arc::new(Notify::new());
            let conn_id = registry.register(
                key.clone(),
                tx.clone(),
                cancel.clone(),
                Arc::clone(&was_replaced),
                Arc::clone(&wake),
            );

            let (app, user, device) = (&key.0, &*key.1, &*key.2);
            let drive = drive_connection(
                socket,
                rx,
                options,
                cancel.clone(),
                was_replaced,
                registry.shutdown.stop.clone(),
                Some(Arc::clone(&drained)),
            );
            let wake_loop = run_device_wake(
                &store,
                &dispatcher,
                &outages,
                app,
                user,
                device,
                &tx,
                &wake,
                &drained,
                &cancel,
                &registry.shutdown.stop,
            );
            // Drive the WebSocket concurrently with DB registration and offline-queue waking so
            // `rx` drains immediately and bursts of >32 offline messages never stall the socket.
            tokio::select! {
                biased;
                _ = drive => {}
                () = wake_loop => unreachable!("wake loop runs until cancelled"),
            }

            let was_active = registry.unregister(&key, conn_id);
            if was_active {
                let node = store.lease().node();
                if let Err(error) = store.unregister_socket(app, user, device, node).await {
                    outages.record_failure(&error);
                }
            }
        });
    }

    /// Signals a connected device's wake loop when a `device_offline` wait commits on this node.
    pub fn wake_if_connected(&self, app: &AppName, user: &str, device: &str) {
        if self.open_count() == 0 || self.shutdown.stop.is_cancelled() {
            return;
        }
        let wake = {
            let state = lock(&self.state);
            state
                .connections
                .get(&(app.clone(), Box::from(user), Box::from(device)))
                .map(|slot| Arc::clone(&slot.wake))
        };
        if let Some(wake) = wake {
            wake.notify_one();
        }
    }

    /// Waits for all active WebSocket connection tasks to close cleanly during node shutdown.
    pub async fn wait_closed(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }
}

/// Target worker driving `(app, ProviderKind::Socket)` for [`TargetWork`].
async fn run_target(
    registry: Arc<SocketRegistry>,
    work: Arc<TargetWork>,
    app: AppName,
    shutdown: Shutdown,
) {
    let mut jobs: Vec<Delivery> = Vec::new();
    let mut done = Vec::new();
    let mut in_flight_map: HashMap<u64, Delivery> = HashMap::new();
    let mut pending: FuturesUnordered<_> = FuturesUnordered::new();
    let mut next_seq: u64 = 0;

    loop {
        let in_flight = in_flight_map.len();
        registry.set_in_flight(&app, in_flight);

        if shutdown.stop.is_cancelled() {
            // Drain remaining in-flight ack futures (connection tasks exit immediately on
            // `shutdown.stop` and resolve them with `ShuttingDown`).
            while let Some((seq, outcome)) = shutdown
                .abort
                .run_until_cancelled(pending.next())
                .await
                .flatten()
            {
                if let Some(delivery) = in_flight_map.remove(&seq) {
                    done.push((delivery, to_result(outcome)));
                }
                if done.len() >= TAKE_BATCH {
                    work.done(&mut done);
                }
            }
            // If `shutdown.abort` fired before all connection tasks replied, hand every remaining
            // delivery back via `work.done` instead of dropping it silently.
            for (_, delivery) in in_flight_map.drain() {
                done.push((delivery, Err(SendError::NotProcessed)));
                if done.len() >= TAKE_BATCH {
                    work.done(&mut done);
                }
            }
            if !done.is_empty() {
                work.done(&mut done);
            }
            registry.set_in_flight(&app, 0);
            return;
        }

        let free = TAKE_BATCH.saturating_sub(in_flight);
        if free > 0 {
            work.take(free, URGENT_RESERVE.min(free), &mut jobs);
        }
        if !jobs.is_empty() {
            for mut delivery in jobs.drain(..) {
                let Some(tx) = registry.lookup(&app, delivery.user(), delivery.device()) else {
                    done.push((delivery, Ok(offline_answer())));
                    continue;
                };
                let request = match work.request(&mut delivery) {
                    Ok(request) => request,
                    Err(refusal) => {
                        done.push((delivery, Err(SendError::Refused(refusal))));
                        continue;
                    }
                };
                let (reply_tx, reply_rx) = oneshot::channel();
                let outbound = Outbound {
                    id: delivery.message_id(),
                    frame: request.body,
                    reply: reply_tx,
                };
                match tx.try_send(outbound) {
                    Ok(()) => {
                        let seq = next_seq;
                        next_seq += 1;
                        in_flight_map.insert(seq, delivery);
                        pending.push(async move {
                            let outcome = reply_rx.await.unwrap_or(DeliveryOutcome::Offline);
                            (seq, outcome)
                        });
                    }
                    Err(
                        mpsc::error::TrySendError::Full(_) | mpsc::error::TrySendError::Closed(_),
                    ) => {
                        // Do not kill a healthy socket on burst overflow: park excess deliveries
                        // as `device_offline` so the connection's wake loop drains them as ACKs
                        // arrive, while `write_timeout`/`ack_timeout` catch truly stalled clients.
                        done.push((delivery, Ok(offline_answer())));
                    }
                }
            }
            if !done.is_empty() {
                work.done(&mut done);
            }
            continue;
        }

        let only_urgent = free <= URGENT_RESERVE;
        tokio::select! {
            biased;
            () = shutdown.stop.cancelled() => {}
            Some((seq, outcome)) = pending.next(), if !pending.is_empty() => {
                if let Some(delivery) = in_flight_map.remove(&seq) {
                    done.push((delivery, to_result(outcome)));
                }
                // Drain any additional already-ready completions in one `work.done` turn.
                while let Some(Some((seq, outcome))) = futures_util::future::poll_fn(|cx| {
                    match pending.poll_next_unpin(cx) {
                        std::task::Poll::Ready(item) => std::task::Poll::Ready(Some(item)),
                        std::task::Poll::Pending => std::task::Poll::Ready(None),
                    }
                })
                .await
                {
                    if let Some(delivery) = in_flight_map.remove(&seq) {
                        done.push((delivery, to_result(outcome)));
                    }
                    if done.len() >= TAKE_BATCH {
                        break;
                    }
                }
                if !done.is_empty() {
                    work.done(&mut done);
                }
            }
            () = work.wanted(only_urgent), if free > 0 => {}
        }
    }
}

fn to_result(outcome: DeliveryOutcome) -> Result<crate::transport::Answer, SendError> {
    match outcome {
        DeliveryOutcome::Acked => Ok(accepted_answer()),
        DeliveryOutcome::Replaced | DeliveryOutcome::ShuttingDown => Err(SendError::NotProcessed),
        DeliveryOutcome::Offline => Ok(offline_answer()),
    }
}

/// Registers the socket in the database, then claims `device_offline` waiting rows for this device
/// in batches bounded by the socket's available outbound channel capacity so bursts never overflow
/// or kill a healthy client.
#[allow(clippy::too_many_arguments)]
async fn run_device_wake(
    store: &Store,
    dispatcher: &Dispatcher<Store>,
    outages: &OutageLog,
    app: &AppName,
    user: &str,
    device: &str,
    tx: &mpsc::Sender<Outbound>,
    wake: &Notify,
    drained: &Notify,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) {
    let node = store.lease().node();
    match store.register_socket(app, user, device, node).await {
        Ok(()) => outages.record_success(),
        Err(error) => outages.record_failure(&error),
    }

    loop {
        if cancel.is_cancelled() || shutdown.is_cancelled() {
            std::future::pending::<()>().await;
        }
        let cap = tx.capacity().min(CLAIM_BATCH);
        if cap == 0 {
            tokio::select! {
                biased;
                () = cancel.cancelled() => std::future::pending::<()>().await,
                () = shutdown.cancelled() => std::future::pending::<()>().await,
                () = drained.notified() => continue,
            }
        }
        let claimed = wake_device_bounded(store, dispatcher, outages, app, user, device, cap).await;
        if claimed >= cap {
            // More offline deliveries may remain; wait for the client to drain/ACK frames before
            // claiming the next batch (with a short fallback in case claimed rows expired).
            tokio::select! {
                biased;
                () = cancel.cancelled() => std::future::pending::<()>().await,
                () = shutdown.cancelled() => std::future::pending::<()>().await,
                () = drained.notified() => {}
                () = sleep(WAKE_DRAIN_FALLBACK) => {}
            }
        } else {
            tokio::select! {
                biased;
                () = cancel.cancelled() => std::future::pending::<()>().await,
                () = shutdown.cancelled() => std::future::pending::<()>().await,
                () = wake.notified() => {}
            }
        }
    }
}

/// Claims up to `limit` `device_offline` waiting deliveries for `(app, user, device)` and hands
/// them to `dispatcher`. Returns the number of rows claimed.
async fn wake_device_bounded(
    store: &Store,
    dispatcher: &Dispatcher<Store>,
    outages: &OutageLog,
    app: &AppName,
    user: &str,
    device: &str,
    limit: usize,
) -> usize {
    let room = dispatcher.waiting_room(Lane::Direct, limit);
    if room == 0 {
        return 0;
    }
    let node = store.lease().node();
    match store
        .take_offline_for_device(node, app, user, device, room as u32)
        .await
    {
        Ok(waits) => {
            outages.record_success();
            let count = waits.len();
            dispatcher.enqueue_waiting(node, waits);
            count
        }
        Err(error) => {
            outages.record_failure(&error);
            0
        }
    }
}

/// Cross-node PostgreSQL poller: ONLY started on PostgreSQL when at least one app enables
/// `[<app>.direct]`, and ONLY executes a query while this node holds at least one open direct
/// WebSocket connection.
pub async fn poll_cross_node(
    sockets: Arc<SocketRegistry>,
    store: Store,
    dispatcher: Arc<Dispatcher<Store>>,
    outages: Arc<OutageLog>,
    shutdown: Shutdown,
) {
    let mut ticks = interval(CROSS_NODE_POLL_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        if sockets.open_count() == 0 {
            let notified = sockets.any_open.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if sockets.open_count() == 0 {
                tokio::select! {
                    () = shutdown.stop.cancelled() => return,
                    () = notified => {}
                }
                // Reset tick phase so the next check happens after the interval, while new
                // connections already ran `wake_device` immediately on connect.
                ticks.reset();
                continue;
            }
        }

        tokio::select! {
            () = shutdown.stop.cancelled() => return,
            _ = ticks.tick() => {}
        }

        if sockets.open_count() == 0 {
            continue;
        }

        loop {
            if shutdown.stop.is_cancelled() || sockets.open_count() == 0 {
                break;
            }
            let room = dispatcher.waiting_room(Lane::Direct, CLAIM_BATCH);
            if room == 0 {
                break;
            }
            let node = store.lease().node();
            match store.take_offline_for_node(node, room as u32).await {
                Ok(waits) => {
                    outages.record_success();
                    let count = waits.len();
                    dispatcher.enqueue_waiting(node, waits);
                    if count < room {
                        break;
                    }
                }
                Err(error) => {
                    outages.record_failure(&error);
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::APP;

    #[test]
    fn second_connection_replaces_first_and_preserves_count() {
        let registry = SocketRegistry::new(Metrics::default(), Shutdown::default());
        let key: SocketKey = (APP.into(), "ann".into(), "linux-1".into());

        let (tx1, _rx1) = mpsc::channel(OUTBOUND_CAPACITY);
        let cancel1 = CancellationToken::new();
        let replaced1 = Arc::new(AtomicBool::new(false));
        let id1 = registry.register(
            key.clone(),
            tx1,
            cancel1.clone(),
            Arc::clone(&replaced1),
            Arc::new(Notify::new()),
        );
        assert_eq!(registry.open_count(), 1);
        assert!(!cancel1.is_cancelled());
        assert!(!replaced1.load(Relaxed));

        // Second connection for the same (app, user, device) cancels the first without inflating
        // the open socket count.
        let (tx2, _rx2) = mpsc::channel(OUTBOUND_CAPACITY);
        let cancel2 = CancellationToken::new();
        let replaced2 = Arc::new(AtomicBool::new(false));
        let id2 = registry.register(
            key.clone(),
            tx2,
            cancel2.clone(),
            Arc::clone(&replaced2),
            Arc::new(Notify::new()),
        );
        assert_ne!(id1, id2);
        assert!(cancel1.is_cancelled());
        assert!(replaced1.load(Relaxed));
        assert!(!cancel2.is_cancelled());
        assert!(!replaced2.load(Relaxed));
        assert_eq!(registry.open_count(), 1);

        // Stale unregister from the first connection must not remove the second connection.
        assert!(!registry.unregister(&key, id1));
        assert_eq!(registry.open_count(), 1);
        assert!(registry.is_connected(&APP.into(), "ann", "linux-1"));

        // Unregistering the active connection removes it cleanly.
        assert!(registry.unregister(&key, id2));
        assert_eq!(registry.open_count(), 0);
        assert!(!registry.is_connected(&APP.into(), "ann", "linux-1"));
    }

    #[test]
    fn admission_stops_when_shutting_down() {
        let shutdown = Shutdown::default();
        let registry = SocketRegistry::new(Metrics::default(), shutdown.clone());
        let permit = registry.try_reserve();
        assert!(permit.is_some());
        drop(permit);

        shutdown.stop.cancel();
        assert!(registry.try_reserve().is_none());
    }
}
