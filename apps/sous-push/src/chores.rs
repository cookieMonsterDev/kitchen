//! Background work that one node does at a time: pruning, erasures, and taking over from nodes that
//! stopped without leaving.

use std::{sync::Arc, time::Duration};

use futures_util::future::join_all;
use tokio::{
    sync::{Notify, watch},
    time::{Instant, sleep},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::{
    model::{millis, now},
    outage::OutageLog,
    shutdown::Shutdown,
    store::{Chore, ChoreGuard, Store, StoreError},
};

/// How often a node looks for work that nobody told it about, and how often old records are deleted.
const PERIOD: Duration = Duration::from_hours(1);

/// A pass over all records costs the same for one user as for many.
const ERASURE_PERIOD: Duration = Duration::from_hours(24);

/// How long after its last case an alert ends whose node is gone.
const ALERT_SILENCE: Duration = Duration::from_hours(1);

/// How long a chore waits after an error.
const RETRY_WAIT: Duration = Duration::from_mins(1);

/// The pause after a step, in times of that step, so that other work gets most of the database.
const PAUSE_FACTOR: u32 = 4;

/// The pause when a step has to wait for another node.
const BLOCKED_PAUSE: Duration = Duration::from_millis(500);

/// How much of a pass can be done twice after a crash.
const SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// Runs until `shutdown.stop`. `due` is told by the dispatcher when there may be something to do.
/// Records are deleted when they are older than `retention`.
pub async fn run(store: Store, retention: Duration, due: Arc<Notify>, shutdown: Shutdown) {
    let chores = Chores {
        store,
        retention,
        stop: shutdown.stop,
        outage: OutageLog::new("background work"),
    };
    let (wake, woken) = watch::channel(());
    let repeat = |chore: &Chore| chores.repeat(*chore, woken.clone());
    let repeat = join_all(Chore::ALL.iter().map(repeat));
    tokio::join!(chores.watch_nodes(&due, wake), repeat);
}

struct Chores {
    store: Store,
    retention: Duration,
    stop: CancellationToken,
    outage: OutageLog,
}

impl Chores {
    /// Takes over from nodes that are gone, and then wakes the chores, which such a node can have had.
    async fn watch_nodes(&self, due: &Notify, wake: watch::Sender<()>) {
        while !self.stop.is_cancelled() {
            match self.store.take_over().await {
                Ok(0) => {}
                Ok(rows) => info!(rows, "took over the work of a node that stopped"),
                Err(error) => self.outage.record_failure(&error),
            }
            wake.send_replace(());
            tokio::select! {
                () = self.stop.cancelled() => {}
                () = due.notified() => {}
                () = sleep(PERIOD) => {}
            }
        }
    }

    /// Does a chore each time when it may be due.
    async fn repeat(&self, chore: Chore, mut woken: watch::Receiver<()>) {
        while woken.changed().await.is_ok() && !self.stop.is_cancelled() {
            match self.do_if_due(chore).await {
                Ok(()) => self.outage.record_success(),
                Err(error) => {
                    self.outage.record_failure(&error);
                    self.pause(RETRY_WAIT).await;
                    woken.mark_changed();
                }
            }
        }
    }

    async fn do_if_due(&self, chore: Chore) -> Result<(), StoreError> {
        let Some(guard) = self.store.take_chore(chore).await? else {
            return Ok(());
        };
        match chore {
            Chore::Prune => self.prune(guard).await,
            Chore::Erase => self.erase(guard).await,
        }
    }

    async fn prune(&self, guard: ChoreGuard) -> Result<(), StoreError> {
        let now = now();
        let alerts = self.store.end_silent_alerts(now - millis(ALERT_SILENCE));
        let alerts = alerts.await?;
        if alerts > 0 {
            info!(alerts, "ended the alerts of nodes that are gone");
        }
        let before = now - millis(self.retention);
        let mut place = Some(Default::default());
        let mut rows = 0;
        while !self.stop.is_cancelled()
            && let Some(current) = place.take()
        {
            let start = Instant::now();
            let step = self.store.prune(before, current).await?;
            rows += step.rows;
            place = step.next;
            self.pause(start.elapsed() * PAUSE_FACTOR).await;
        }
        if rows > 0 {
            info!(rows, "deleted old records");
        }
        // What was deleted is gone, so the next pass can begin at the start.
        let next_at = if place.is_none() {
            now + millis(PERIOD)
        } else {
            now
        };
        self.store.end_chore(guard, next_at).await
    }

    async fn erase(&self, mut guard: ChoreGuard) -> Result<(), StoreError> {
        let Some(mut pass) = self.store.begin_erasures(&guard).await? else {
            return Ok(());
        };
        debug!("began to erase users");
        let mut users = 0;
        let mut saved_at = Instant::now();
        while !self.stop.is_cancelled() {
            let start = Instant::now();
            let step = self.store.erase_step(pass).await?;
            users += step.users;
            let Some(next) = step.next else {
                info!(users, "erased users");
                guard.cursor = None;
                let next_at = pass.began_at + millis(ERASURE_PERIOD);
                return self.store.end_chore(guard, next_at).await;
            };
            let is_blocked = step.users == 0 && next == pass;
            pass = next;
            guard.cursor = Some(pass.to_string().into());
            if saved_at.elapsed() >= SAVE_INTERVAL {
                saved_at = Instant::now();
                if !self.store.save_chore(&guard).await? {
                    return Ok(());
                }
            }
            let pause = start.elapsed() * PAUSE_FACTOR;
            self.pause(if is_blocked { BLOCKED_PAUSE } else { pause })
                .await;
        }
        self.store.end_chore(guard, now()).await
    }

    /// Waits, but not when the node stops.
    async fn pause(&self, duration: Duration) {
        tokio::select! {
            () = self.stop.cancelled() => {}
            () = sleep(duration) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use kitchen_telemetry::testing::Logs;
    use tokio::time::timeout;

    use super::*;
    use crate::{store::testing::TestDatabase, testing::APP};

    fn chores(store: &Store) -> Chores {
        Chores {
            store: store.clone(),
            retention: Duration::from_hours(24 * 30),
            stop: CancellationToken::new(),
            outage: OutageLog::new("background work"),
        }
    }

    #[tokio::test]
    async fn does_a_chore_to_its_end_and_not_again_soon() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let (logs, _guards) = Logs::collect();
        let chores = chores(&store);
        for user in ["ann", "bob"] {
            store.erase(&APP.into(), user).await.unwrap();
        }
        for chore in Chore::ALL {
            chores.do_if_due(*chore).await.unwrap();
            assert!(store.take_chore(*chore).await.unwrap().is_none());
        }
        let lines = logs.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("erased users") && lines[0].contains("users=2"));
        assert!(!lines[0].contains("ann"));

        // The next pass is a day after this one.
        store.erase(&APP.into(), "cid").await.unwrap();
        assert!(store.take_chore(Chore::Erase).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_node_that_stops_leaves_its_chores_to_the_others() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let other = database.open().await;
        store.erase(&APP.into(), "ann").await.unwrap();
        let chores = chores(&store);
        chores.stop.cancel();
        for chore in Chore::ALL {
            chores.do_if_due(*chore).await.unwrap();
            assert!(other.take_chore(*chore).await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn an_error_does_not_keep_a_node_from_stopping() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let chores = chores(&store);
        let (wake, woken) = watch::channel(());
        store.close().await;
        wake.send_replace(());
        let repeat = chores.repeat(Chore::Prune, woken);
        let stop = async {
            tokio::task::yield_now().await;
            chores.stop.cancel();
        };
        let both = async { tokio::join!(repeat, stop) };
        timeout(Duration::from_secs(10), both).await.unwrap();
    }

    #[tokio::test]
    async fn does_what_becomes_due_until_the_node_stops() {
        let (logs, _guards) = Logs::collect();
        let database = TestDatabase::new();
        let store = database.open().await;
        let due = Arc::new(Notify::new());
        let shutdown = Shutdown::default();
        let retention = Duration::from_hours(24 * 30);
        let run = run(store.clone(), retention, Arc::clone(&due), shutdown.clone());
        let run = tokio::spawn(run);
        store.erase(&APP.into(), "ann").await.unwrap();
        due.notify_one();
        let erased = async {
            while !logs.lines().iter().any(|line| line.contains("users=1")) {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(10), erased).await.unwrap();
        shutdown.stop.cancel();
        timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap();
    }
}
