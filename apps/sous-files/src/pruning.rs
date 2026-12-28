//! Deletes old records, as far as the configuration asks for it.

use std::{sync::Arc, time::Duration};

use jiff::Timestamp;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    config::Retention,
    model::{EventStatus, UploadStatus},
    store::{Lease, MAX_ROWS, ROUND_INTERVAL, Records, Store, StoreError},
    worker::{self, LeaseKeeper, Shutdown},
};

/// Time to the next round after one that failed somewhere. That one goes on with what is left.
const RETRY_DELAY: Duration = Duration::from_mins(5);

/// After each step, a round rests for this many times as long as the step took. A database with much to
/// do makes the steps slower, and so also the rests longer.
const REST_FACTOR: u32 = 4;

/// Runs a round whenever one is due, until the shutdown.
pub async fn run(keeper: LeaseKeeper, retention: Retention, shutdown: Shutdown) {
    let (taker, stop) = (keeper.clone(), shutdown.stop.clone());
    worker::run(
        "pruning",
        1,
        Arc::default(),
        Arc::clone(&keeper.outage_log),
        shutdown,
        async move |_| {
            let taken = taker.store.take_pruning(taker.duration).await?;
            Ok(taken.into_iter().collect())
        },
        move |lease: Lease| {
            let keeper = keeper.clone();
            let pruner = Pruner {
                store: keeper.store.clone(),
                retention,
                stop: stop.clone(),
            };
            async move {
                keeper.hold(&lease, pruner.run(&lease)).await;
            }
        },
    )
    .await;
}

/// How many records a round deleted. The jobs and events of the uploads do not count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Deleted {
    events: u64,
    uploads: u64,
}

struct Pruner {
    store: Store,
    retention: Retention,
    stop: CancellationToken,
}

impl Pruner {
    async fn run(&self, lease: &Lease) {
        let mut deleted = Deleted::default();
        let is_complete = self.run_round(Timestamp::now(), &mut deleted).await;
        let Deleted { events, uploads } = deleted;
        if deleted != Deleted::default() {
            info!(events, uploads, "deleted old records");
        }
        let delay = if self.stop.is_cancelled() {
            // Another node, or this one after its next start, goes on at once.
            Duration::ZERO
        } else if is_complete {
            ROUND_INTERVAL
        } else {
            RETRY_DELAY
        };
        let ended = self.store.end_pruning(lease, Timestamp::now() + delay);
        // The next round then starts when the lease ends.
        if let Err(error) = ended.await {
            warn!(%error, "cannot record the end of a search for old records");
        }
    }

    /// Looks once at everything that is older than its period, and deletes what can go. Returns
    /// whether nothing failed. Ends early at a shutdown.
    async fn run_round(&self, now: Timestamp, deleted: &mut Deleted) -> bool {
        let mut is_complete = true;
        let mut api_key = String::new();
        loop {
            api_key = match self.store.next_api_key(&api_key).await {
                Ok(Some(next)) => next,
                Ok(None) => return is_complete,
                Err(error) => {
                    warn!(%error, "cannot look for old records");
                    return false;
                }
            };
            // The records of one API key must not keep those of the others.
            if let Err(error) = self.prune_api_key(&api_key, now, deleted).await {
                warn!(api_key, %error, "cannot delete old records");
                is_complete = false;
            }
        }
    }

    async fn prune_api_key(
        &self,
        api_key: &str,
        now: Timestamp,
        deleted: &mut Deleted,
    ) -> Result<(), StoreError> {
        for (records, period) in periods(&self.retention) {
            let count = match records {
                Records::Events(_) => &mut deleted.events,
                Records::Uploads(_) => &mut deleted.uploads,
            };
            self.prune(api_key, records, now - period, count).await?;
        }
        Ok(())
    }

    async fn prune(
        &self,
        api_key: &str,
        records: Records,
        cutoff: Timestamp,
        count: &mut u64,
    ) -> Result<(), StoreError> {
        let mut after = String::new();
        while !self.stop.is_cancelled() {
            let found = self.store.find_old(api_key, records, cutoff, &after);
            let found = self.step(found).await?;
            let Some(last) = found.last else {
                break;
            };
            after = last;
            for batch in found.batches {
                if let Records::Uploads(status) = records
                    && batch.rows > MAX_ROWS
                {
                    let id = &batch.ids[0];
                    let is_old = self.store.is_old_upload(id, status, cutoff);
                    if !self.step(is_old).await? {
                        continue;
                    }
                    if !self.shrink(id, status, cutoff).await? {
                        continue;
                    }
                }
                if self.stop.is_cancelled() {
                    break;
                }
                let pruned = self.store.prune(records, cutoff, batch.ids);
                *count += self.step(pruned).await?;
            }
        }
        Ok(())
    }

    /// Deletes most rows of an upload that has too many for one transaction. Returns whether the
    /// rest fits into one, which is not so after a shutdown or when the upload is not old any more.
    async fn shrink(
        &self,
        id: &str,
        status: UploadStatus,
        cutoff: Timestamp,
    ) -> Result<bool, StoreError> {
        let detached = self.store.detach_upload(id, status, cutoff);
        if !self.step(detached).await? {
            return Ok(false);
        }
        while !self.stop.is_cancelled() {
            let pruned = self.store.prune_rows_of_detached(id, cutoff);
            if self.step(pruned).await? < MAX_ROWS {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn step<T>(&self, work: impl Future<Output = T>) -> T {
        with_rest(&self.stop, work).await
    }
}

/// Runs a step of a round, and rests after it, but not during a shutdown.
async fn with_rest<T>(stop: &CancellationToken, work: impl Future<Output = T>) -> T {
    let started_at = Instant::now();
    let result = work.await;
    tokio::select! {
        () = stop.cancelled() => {}
        () = sleep(started_at.elapsed() * REST_FACTOR) => {}
    }
    result
}

/// What to delete, and after which period. Events come first, so that uploads have fewer left.
fn periods(retention: &Retention) -> impl Iterator<Item = (Records, Duration)> {
    let Retention {
        events,
        failed_uploads,
        completed_uploads,
    } = *retention;
    [
        (Records::Events(EventStatus::Delivered), events),
        (Records::Events(EventStatus::Failed), events),
        (Records::Uploads(UploadStatus::Expired), failed_uploads),
        (Records::Uploads(UploadStatus::Rejected), failed_uploads),
        (Records::Uploads(UploadStatus::Completed), completed_uploads),
    ]
    .into_iter()
    .filter_map(|(records, period)| Some((records, period?)))
}

#[cfg(test)]
mod tests {
    use kitchen_telemetry::testing::Logs;
    use sqlx::{AnyConnection, AssertSqlSafe, Executor};
    use tokio::time::timeout;

    use super::*;
    use crate::{
        model::{NewUpload, first_id_at},
        store::testing::{PAGE, TestDatabase},
        testing::{LEASE, NO_LIMITS, lease_keeper, new_upload},
    };

    const PATIENCE: Duration = Duration::from_secs(20);

    const PERIOD: Duration = Duration::from_hours(24 * 7);

    const FAILED_UPLOADS: Retention = Retention {
        events: None,
        failed_uploads: Some(PERIOD),
        completed_uploads: None,
    };

    struct Fixture {
        store: Store,
        connection: AnyConnection,
        database: TestDatabase,
    }

    impl Fixture {
        async fn new() -> Self {
            let database = TestDatabase::new();
            Self {
                store: database.open().await,
                connection: database.connect().await,
                database,
            }
        }

        /// An upload that ended a moment longer ago than the period, and an event of it.
        async fn create(&mut self, key: &str, status: &str) {
            let now = Timestamp::now();
            let ended_at = now - PERIOD - Duration::from_secs(1);
            // Sorts like one of that time.
            let id = format!("{}{key}", first_id_at("upl", ended_at));
            let upload = NewUpload {
                id: id.clone(),
                ..new_upload(key)
            };
            self.store.create_upload(upload, NO_LIMITS).await.unwrap();
            let time = ended_at.as_millisecond();
            let event_id = id.replace("upl_", "evt_");
            self.change(&format!(
                "UPDATE uploads SET status = '{status}', due_at = NULL, finished_at = {time}, \
                 checks_end_at = {time} WHERE id = '{id}'"
            ))
            .await;
            self.change(&format!(
                "INSERT INTO events (id, upload_id, api_key_id, type, payload, status, tries, \
                 created_at) SELECT '{event_id}', id, api_key_id, 'upload.{status}', '{{}}', \
                 'delivered', 1, {time} FROM uploads WHERE id = '{id}'"
            ))
            .await;
        }

        async fn change(&mut self, query: &str) {
            let query = AssertSqlSafe(query.to_owned());
            self.connection.execute(query).await.unwrap();
        }

        async fn number(&mut self, query: &str) -> i64 {
            let query = sqlx::query_scalar(AssertSqlSafe(query.to_owned()));
            query.fetch_one(&mut self.connection).await.unwrap()
        }

        /// The time until the next round.
        async fn next_round_in(&mut self) -> Duration {
            let due_at = self.number("SELECT due_at FROM pruning").await;
            let due_at = Timestamp::from_millisecond(due_at).unwrap();
            due_at
                .duration_since(Timestamp::now())
                .try_into()
                .unwrap_or_default()
        }

        fn pruner(&self, retention: Retention) -> Pruner {
            Pruner {
                store: self.store.clone(),
                retention,
                stop: CancellationToken::new(),
            }
        }

        /// Returns whether nothing failed, and the number of deleted uploads.
        async fn run_round(&self, retention: Retention) -> (bool, u64) {
            let mut deleted = Deleted::default();
            let pruner = self.pruner(retention);
            let round = pruner.run_round(Timestamp::now(), &mut deleted);
            let is_complete = timeout(PATIENCE, round).await.expect("the round ends");
            (is_complete, deleted.uploads)
        }

        /// Takes the search for old records, which must be due, and does it.
        async fn run(&self, pruner: &Pruner) {
            let lease = self.take().await.expect("a round is due");
            let round = pruner.run(&lease);
            timeout(PATIENCE, round).await.expect("the round ends");
        }

        /// Lets the deletion of the uploads that exist fail.
        async fn keep_uploads(&mut self) {
            self.change("CREATE TABLE holders (id TEXT REFERENCES uploads (id))")
                .await;
            self.change("INSERT INTO holders SELECT id FROM uploads")
                .await;
        }

        /// Adds events that were delivered long ago to the only upload.
        async fn add_events(&mut self, count: u64) {
            for number in 0..count {
                self.change(&format!(
                    "INSERT INTO events (id, upload_id, api_key_id, type, payload, status, tries, \
                     created_at) SELECT 'evt_{number}', id, api_key_id, 'file.ready', '{{}}', \
                     'delivered', 1, 1 FROM uploads"
                ))
                .await;
            }
        }

        async fn take(&self) -> Option<Lease> {
            self.store.take_pruning(LEASE).await.unwrap()
        }
    }

    #[tokio::test]
    async fn deletes_only_the_records_that_have_a_period() {
        let period = Some(PERIOD);
        let none = Retention::default();
        for (retention, events, uploads) in [
            (none, 0, vec![]),
            (
                Retention {
                    events: period,
                    ..none
                },
                4,
                vec![],
            ),
            (FAILED_UPLOADS, 0, vec!["expired", "rejected"]),
            (
                Retention {
                    completed_uploads: period,
                    ..none
                },
                0,
                vec!["completed"],
            ),
        ] {
            let mut fixture = Fixture::new().await;
            let all = ["completed", "expired", "pending", "rejected"];
            for (key, status) in all.iter().enumerate() {
                fixture.create(&key.to_string(), status).await;
            }
            let mut deleted = Deleted::default();
            let round = fixture.pruner(retention);
            let round = round.run_round(Timestamp::now(), &mut deleted);
            assert!(timeout(PATIENCE, round).await.expect("the round ends"));
            let expected = Deleted {
                events,
                uploads: uploads.len() as u64,
            };
            assert_eq!(deleted, expected);
            let left = "SELECT status FROM uploads ORDER BY status";
            let left: Vec<String> = sqlx::query_scalar(left)
                .fetch_all(&mut fixture.connection)
                .await
                .unwrap();
            let expected = all.iter().filter(|status| !uploads.contains(status));
            assert!(left.iter().eq(expected), "{left:?}");
        }
    }

    /// The records of an API key do not hide its later ones, or those of others.
    #[tokio::test]
    async fn looks_at_all_records_of_all_api_keys() {
        let mut fixture = Fixture::new().await;
        for key in 0..=PAGE {
            fixture.create(&format!("{key:03}"), "rejected").await;
        }
        // The bucket kept these files.
        let last = format!("{PAGE:03}");
        fixture
            .change(&format!(
                "UPDATE uploads SET api_key_id = 'app', is_file_kept = CASE WHEN key = '{last}' \
                 THEN 0 ELSE 1 END"
            ))
            .await;
        fixture.create("other", "rejected").await;
        assert_eq!(fixture.run_round(FAILED_UPLOADS).await, (true, 2));
        assert_eq!(
            fixture.number("SELECT COUNT(*) FROM uploads").await,
            PAGE as i64
        );
    }

    #[tokio::test]
    async fn a_failure_does_not_keep_the_records_of_other_api_keys() {
        let mut fixture = Fixture::new().await;
        fixture.create("1", "expired").await;
        fixture
            .change("UPDATE uploads SET api_key_id = 'app'")
            .await;
        fixture.keep_uploads().await;
        fixture.create("2", "expired").await;
        let (logs, _guards) = Logs::collect();
        assert_eq!(fixture.run_round(FAILED_UPLOADS).await, (false, 1));
        let lines = logs.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("cannot delete old records") && lines[0].contains("app"));
        let left = "SELECT COUNT(*) FROM uploads WHERE api_key_id = 'app'";
        assert_eq!(fixture.number(left).await, 1);
    }

    /// Also when the round before it stopped in the middle.
    #[tokio::test]
    async fn deletes_an_upload_with_many_rows() {
        let mut fixture = Fixture::new().await;
        let retention = Retention {
            completed_uploads: Some(PERIOD),
            ..Retention::default()
        };
        for is_detached in [false, true] {
            fixture.create("1", "completed").await;
            fixture.add_events(2 * MAX_ROWS).await;
            if is_detached {
                fixture.change("UPDATE uploads SET api_key_id = id").await;
            }
            // It is not over yet.
            fixture
                .change("UPDATE events SET due_at = 1 WHERE id = 'evt_7'")
                .await;
            let of_nobody = "SELECT COUNT(*) FROM uploads WHERE api_key_id = id";
            let before = fixture.number(of_nobody).await;
            assert_eq!(fixture.run_round(retention).await, (true, 0));
            assert_eq!(fixture.number(of_nobody).await, before);
            fixture.change("UPDATE events SET due_at = NULL").await;
            assert_eq!(fixture.run_round(retention).await, (true, 1));
            assert_eq!(fixture.number("SELECT COUNT(*) FROM events").await, 0);
            fixture.change("DELETE FROM used_keys").await;
        }
    }

    /// What the earlier transactions deleted stays deleted when the last one fails.
    #[tokio::test]
    async fn deletes_many_rows_in_several_transactions() {
        let mut fixture = Fixture::new().await;
        fixture.create("1", "completed").await;
        fixture.add_events(2 * MAX_ROWS).await;
        fixture.keep_uploads().await;
        let retention = Retention {
            completed_uploads: Some(PERIOD),
            ..Retention::default()
        };
        assert_eq!(fixture.run_round(retention).await, (false, 0));
        assert_eq!(fixture.number("SELECT COUNT(*) FROM events").await, 0);
        assert_eq!(fixture.number("SELECT COUNT(*) FROM uploads").await, 1);
    }

    /// The rest of its rows would be too many for the transaction that deletes the upload.
    #[tokio::test]
    async fn a_shutdown_keeps_an_upload_that_still_has_many_rows() {
        let mut fixture = Fixture::new().await;
        fixture.create("1", "completed").await;
        fixture.add_events(2 * MAX_ROWS).await;
        let pruner = fixture.pruner(Retention::default());
        let records = Records::Uploads(UploadStatus::Completed);
        let cutoff = Timestamp::now() - PERIOD;
        let mut count = 0;
        // The search has started, and waits for one of these.
        let readers = fixture.store.take_readers().await;
        let pruned = pruner.prune("web", records, cutoff, &mut count);
        let stopped = async {
            pruner.stop.cancel();
            drop(readers);
        };
        let ended = timeout(PATIENCE, async { tokio::join!(pruned, stopped) });
        ended.await.expect("the round ends").0.unwrap();
        assert_eq!(count, 0);
        let detached = "SELECT COUNT(*) FROM uploads WHERE api_key_id = id";
        assert_eq!(fixture.number(detached).await, 1);
        let events = fixture.number("SELECT COUNT(*) FROM events").await;
        assert_eq!(events, 2 * MAX_ROWS as i64 + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn rests_after_each_step_unless_the_node_stops() {
        let stop = CancellationToken::new();
        for (is_stopped, seconds) in [(false, 5), (true, 1)] {
            if is_stopped {
                stop.cancel();
            }
            let started_at = Instant::now();
            with_rest(&stop, sleep(Duration::from_secs(1))).await;
            assert_eq!(started_at.elapsed().as_secs(), seconds);
        }
    }

    #[tokio::test]
    async fn keeps_its_lease_during_a_long_round() {
        let mut fixture = Fixture::new().await;
        fixture.create("1", "expired").await;
        let shutdown = Shutdown::default();
        let keeper = LeaseKeeper {
            duration: Duration::from_millis(30),
            ..lease_keeper(&fixture.store, &shutdown)
        };
        // The round waits for one of these.
        let readers = fixture.store.take_readers().await;
        let running = tokio::spawn(run(keeper, FAILED_UPLOADS, shutdown.clone()));
        let renewed = async {
            let mut last = 0;
            let mut renewals = 0;
            while renewals < 3 {
                let due_at = fixture.number("SELECT due_at FROM pruning").await;
                if due_at > last {
                    (last, renewals) = (due_at, renewals + 1);
                }
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(PATIENCE, renewed)
            .await
            .expect("the lease is renewed");
        drop(readers);
        shutdown.stop.cancel();
        timeout(PATIENCE, running).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn runs_a_round_now_and_the_next_one_a_day_later() {
        let mut fixture = Fixture::new().await;
        fixture.create("1", "expired").await;
        let shutdown = Shutdown::default();
        let keeper = lease_keeper(&fixture.store, &shutdown);
        let running = tokio::spawn(run(keeper, FAILED_UPLOADS, shutdown.clone()));
        let ended = async {
            // The lease is much shorter.
            while fixture.next_round_in().await < ROUND_INTERVAL / 2 {
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(PATIENCE, ended).await.expect("the round ends");
        assert_eq!(fixture.number("SELECT COUNT(*) FROM uploads").await, 0);
        assert!(fixture.next_round_in().await <= ROUND_INTERVAL);
        shutdown.stop.cancel();
        timeout(PATIENCE, running).await.unwrap().unwrap();
        assert!(fixture.take().await.is_none(), "also after a restart");
    }

    #[tokio::test]
    async fn another_node_goes_on_after_a_shutdown() {
        let mut fixture = Fixture::new().await;
        for key in 0..250 {
            fixture.create(&key.to_string(), "expired").await;
        }
        let count = "SELECT COUNT(*) FROM uploads";
        let pruner = fixture.pruner(FAILED_UPLOADS);
        let stop = pruner.stop.clone();
        let lease = fixture.take().await.unwrap();
        let running = tokio::spawn(async move { pruner.run(&lease).await });
        let started = async {
            while fixture.number(count).await == 250 {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(PATIENCE, started).await.expect("the round starts");
        stop.cancel();
        timeout(PATIENCE, running).await.unwrap().unwrap();

        fixture.store = fixture.database.open().await;
        fixture.run(&fixture.pruner(FAILED_UPLOADS)).await;
        assert_eq!(fixture.number(count).await, 0);
        assert!(fixture.take().await.is_none());
    }

    #[tokio::test]
    async fn starts_nothing_during_a_shutdown() {
        let mut fixture = Fixture::new().await;
        fixture.create("1", "expired").await;
        let pruner = fixture.pruner(FAILED_UPLOADS);
        pruner.stop.cancel();
        // A search would fail.
        fixture.change("ALTER TABLE jobs RENAME TO hidden").await;
        let (logs, _guards) = Logs::collect();
        fixture.run(&pruner).await;
        assert_eq!(logs.lines(), [""; 0]);
        assert_eq!(fixture.number("SELECT COUNT(*) FROM uploads").await, 1);
        assert!(fixture.take().await.is_some());
    }

    #[tokio::test]
    async fn tries_again_soon_after_a_failure() {
        let mut fixture = Fixture::new().await;
        fixture.create("1", "expired").await;
        fixture.change("ALTER TABLE uploads RENAME TO hidden").await;
        let (logs, _guards) = Logs::collect();
        fixture.run(&fixture.pruner(FAILED_UPLOADS)).await;
        let lines = logs.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("cannot look for old records"));
        let next = fixture.next_round_in().await;
        assert!(next > LEASE && next <= RETRY_DELAY, "{next:?}");

        fixture.change("ALTER TABLE hidden RENAME TO uploads").await;
        fixture.change("UPDATE pruning SET due_at = 0").await;
        fixture.run(&fixture.pruner(FAILED_UPLOADS)).await;
        assert_eq!(fixture.number("SELECT COUNT(*) FROM uploads").await, 0);
    }
}
