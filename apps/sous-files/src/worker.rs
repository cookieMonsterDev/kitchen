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

use crate::store::{Lease, Store, StoreError};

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
        let taken = take(free as u32).await.unwrap_or_else(|error| {
            warn!(worker = name, %error, "cannot take work");
            Vec::new()
        });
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
                    Ok(true) => {}
                    Ok(false) => {
                        warn!(id = lease.id, "lost the lease on running work");
                        return None;
                    }
                    // The lease may outlast a short database failure, so keep working.
                    // Results are only recorded under a valid lease.
                    Err(error) => warn!(id = lease.id, %error, "cannot renew a lease"),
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

    use super::*;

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
}
