//! The loop behind every kind of background work: take due work under a lease, run it with
//! bounded concurrency, and hand back what a shutdown interrupts.

use std::{future::Future, sync::Arc, time::Duration};

use tokio::{
    sync::Notify,
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval_at, sleep},
};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use crate::{
    outage::OutageLog,
    store::{Lease, Store, StoreError},
};

/// How soon a node notices work that another node or the clock made due.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Default)]
pub struct Shutdown {
    /// Take no more work.
    pub stop: CancellationToken,
    /// Give up the work that is still running.
    pub abort: CancellationToken,
}

/// Runs until `shutdown.stop`, then waits for the work that is under way.
///
/// `concurrency` is at least 1. `take` leases at most the given number of items. `wanted` wakes
/// the loop early.
pub async fn run<T, Work>(
    name: &'static str,
    concurrency: usize,
    wanted: Arc<Notify>,
    outage_log: Arc<OutageLog>,
    shutdown: Shutdown,
    take: impl AsyncFn(u32) -> Result<Vec<T>, StoreError>,
    work: impl Fn(T) -> Work,
) where
    Work: Future<Output = ()> + Send + 'static,
{
    let mut running = JoinSet::new();
    while !shutdown.stop.is_cancelled() {
        // Created before work is taken, so that it catches a wake-up in the meantime.
        let wanted = wanted.notified();
        let free = concurrency - running.len();
        let taken = match take(free as u32).await {
            Ok(taken) => {
                outage_log.record_success();
                taken
            }
            Err(error) => {
                outage_log.record_failure(name, &error);
                Vec::new()
            }
        };
        let is_full = taken.len() == free;
        for item in taken {
            running.spawn(work(item));
        }
        tokio::select! {
            () = shutdown.stop.cancelled() => {}
            // Without room, nothing could be taken. Once there is some, the loop looks for work
            // that became due in the meantime.
            Some(result) = running.join_next(), if is_full => log_panic(name, result),
            () = wanted, if !is_full => {}
            () = sleep(POLL_INTERVAL), if !is_full => {}
        }
        while let Some(result) = running.try_join_next() {
            log_panic(name, result);
        }
    }
    while let Some(result) = running.join_next().await {
        log_panic(name, result);
    }
}

fn log_panic(name: &'static str, result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        // The lease ends by itself and the work is tried again.
        error!(worker = name, %error, "work panicked");
    }
}

/// Keeps the leases on running work.
#[derive(Clone)]
pub struct LeaseKeeper {
    pub store: Store,
    pub duration: Duration,
    pub abort: CancellationToken,
    /// Shared by the workers. Renewals do not report to it.
    pub outage_log: Arc<OutageLog>,
}

impl LeaseKeeper {
    /// Runs `work` while renewing its lease. Returns `None` when the lease was lost or the
    /// shutdown gave up on it; the work is then dropped, and in the second case handed
    /// back.
    pub async fn hold<T>(&self, lease: &Lease, work: impl Future<Output = T>) -> Option<T> {
        let period = self.duration / 3;
        let mut renewals = interval_at(Instant::now() + period, period);
        renewals.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tokio::pin!(work);
        let mut is_failure_logged = false;
        loop {
            tokio::select! {
                result = &mut work => return Some(result),
                () = self.abort.cancelled() => {
                    if let Err(error) = self.store.release_lease(lease).await {
                        warn!(id = lease.id, %error, "cannot hand work back early");
                    }
                    return None;
                }
                _ = renewals.tick() => match self.store.renew_lease(lease, self.duration).await {
                    Ok(true) => is_failure_logged = false,
                    Ok(false) => {
                        warn!(id = lease.id, "lost the lease on running work");
                        return None;
                    }
                    // The lease may outlast a short database failure, so keep working.
                    // Results are only recorded under a valid lease.
                    Err(error) => {
                        if !is_failure_logged {
                            warn!(id = lease.id, %error, "cannot renew a lease");
                        }
                        is_failure_logged = true;
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Wake, Waker},
    };

    use futures_util::future::join_all;
    use kitchen_telemetry::testing::Logs;
    use sqlx::Executor;
    use tokio::time::timeout;

    use super::*;
    use crate::{
        store::testing::{CheckReason, TestDatabase},
        testing::{NO_LIMITS, lease_keeper, new_upload},
    };

    #[derive(Default)]
    struct WakeCounter(AtomicUsize);

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_worker_sleeps_until_it_has_room_for_what_became_due() {
        let (wanted, finished) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (due, started) = (Mutex::new(vec!["first"]), Mutex::new(vec![]));
        let mut worker = pin!(run(
            "test",
            1,
            Arc::clone(&wanted),
            Arc::default(),
            Shutdown::default(),
            async |limit| {
                let mut due = due.lock().unwrap();
                let count = due.len().min(limit as usize);
                Ok(due.drain(..count).collect())
            },
            |item| {
                started.lock().unwrap().push(item);
                let finished = Arc::clone(&finished);
                async move { finished.notified().await }
            },
        ));
        let wakes = Arc::new(WakeCounter::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut context = Context::from_waker(&waker);
        assert!(worker.as_mut().poll(&mut context).is_pending());
        assert_eq!(*started.lock().unwrap(), ["first"]);

        due.lock().unwrap().push("second");
        wanted.notify_waiters();
        sleep(3 * POLL_INTERVAL).await;
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);

        finished.notify_one();
        sleep(Duration::from_millis(1)).await;
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        assert!(worker.as_mut().poll(&mut context).is_pending());
        assert_eq!(*started.lock().unwrap(), ["first", "second"]);
    }

    #[tokio::test(start_paused = true)]
    async fn workers_log_an_outage_together_and_try_as_often_as_before() {
        const FAILED_POLLS: usize = 20;
        // The last one comes 30 seconds after the first that succeeds.
        const POLLS: usize = FAILED_POLLS + 61;
        let (logs, _guards) = Logs::collect();
        let outage_log = Arc::<OutageLog>::default();
        let polls = AtomicUsize::new(0);
        let workers = ["checks", "webhooks"].map(|name| {
            run(
                name,
                1,
                Arc::default(),
                Arc::clone(&outage_log),
                Shutdown::default(),
                async |_| {
                    if polls.fetch_add(1, Ordering::Relaxed) < 2 * FAILED_POLLS {
                        return Err(StoreError::Busy);
                    }
                    Ok(Vec::<()>::new())
                },
                |()| async {},
            )
        });
        let time = POLL_INTERVAL * POLLS as u32 - Duration::from_millis(1);
        assert!(timeout(time, join_all(workers)).await.is_err());
        assert_eq!(polls.load(Ordering::Relaxed), 2 * POLLS);
        let lines = logs.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("cannot take work"));
        assert!(lines[1].contains("can take work again"));
    }

    #[tokio::test]
    async fn logs_the_first_of_several_failures_to_renew_a_lease() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let upload = new_upload("a.png");
        store.create_upload(upload, NO_LIMITS).await.unwrap();
        let duration = Duration::from_millis(30);
        let taken = store.take_checks_for(CheckReason::Schedule, "photos", 1, duration);
        let lease = &taken.await.unwrap()[0].lease;
        let keeper = LeaseKeeper {
            duration,
            ..lease_keeper(&store, &Shutdown::default())
        };
        let mut connection = database.connect().await;
        let (logs, _guards) = Logs::collect();
        let work = async {
            for _ in 0..2 {
                let hide = "ALTER TABLE uploads RENAME TO hidden";
                connection.execute(hide).await.unwrap();
                let mut lines = Vec::new();
                while lines.is_empty() {
                    sleep(Duration::from_millis(1)).await;
                    lines = logs.lines();
                }
                sleep(duration).await;
                lines.extend(logs.lines());
                assert_eq!(lines.len(), 1, "{lines:?}");
                assert!(lines[0].contains("cannot renew a lease"));

                let restore = "ALTER TABLE hidden RENAME TO uploads";
                connection.execute(restore).await.unwrap();
                let mut due_at = async || -> i64 {
                    let query = sqlx::query_scalar("SELECT due_at FROM uploads");
                    query.fetch_one(&mut connection).await.unwrap()
                };
                let before = due_at().await;
                while due_at().await == before {
                    sleep(Duration::from_millis(1)).await;
                }
            }
        };
        let held = timeout(Duration::from_secs(10), keeper.hold(lease, work)).await;
        assert!(held.expect("each renewal has an effect").is_some());
    }
}
