//! Logs an outage of the database once for the whole node, however many workers notice it.

use std::{
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use tokio::time::Instant;
use tracing::{info, warn};

use crate::store::StoreError;

/// How often an outage that lasts is logged again.
const REMINDER_INTERVAL: Duration = Duration::from_mins(5);

/// How long no worker may fail until an outage is over. Asking for work can take 15 seconds to fail,
/// so one worker that succeeds meanwhile proves little. It also keeps a database that fails again and
/// again from starting an outage each time.
const RECOVERY_TIME: Duration = Duration::from_secs(30);

/// All workers of a node report to the same one whether they could ask for work.
#[derive(Default)]
pub struct OutageLog {
    current: Mutex<Option<Outage>>,
}

struct Outage {
    began_at: Instant,
    logged_at: Instant,
    failures: u64,
    /// The first success since the last failure.
    recovered_at: Option<Instant>,
}

impl OutageLog {
    pub fn record_failure(&self, worker: &'static str, error: &StoreError) {
        let mut current = self.lock();
        let now = Instant::now();
        end_if_over(&mut current, now);
        let Some(outage) = &mut *current else {
            warn!(worker, %error, "cannot take work");
            *current = Some(Outage {
                began_at: now,
                logged_at: now,
                failures: 1,
                recovered_at: None,
            });
            return;
        };
        outage.failures += 1;
        outage.recovered_at = None;
        if now - outage.logged_at >= REMINDER_INTERVAL {
            outage.logged_at = now;
            warn!(
                worker,
                %error,
                outage_seconds = (now - outage.began_at).as_secs(),
                failures = outage.failures,
                "still cannot take work"
            );
        }
    }

    pub fn record_success(&self) {
        let mut current = self.lock();
        let now = Instant::now();
        if let Some(outage) = &mut *current {
            outage.recovered_at.get_or_insert(now);
        }
        end_if_over(&mut current, now);
    }

    fn lock(&self) -> MutexGuard<'_, Option<Outage>> {
        self.current.lock().expect("no panic while locked")
    }
}

/// Only the next report of a worker notices the end. That is soon enough without a task that waits for
/// it, and later only while every worker is busy.
fn end_if_over(current: &mut Option<Outage>, now: Instant) {
    let recovered_at = current.as_ref().and_then(|outage| outage.recovered_at);
    let Some(recovered_at) = recovered_at.filter(|time| now - *time >= RECOVERY_TIME) else {
        return;
    };
    if let Some(outage) = current.take() {
        info!(
            outage_seconds = (recovered_at - outage.began_at).as_secs(),
            failures = outage.failures,
            "can take work again"
        );
    }
}

#[cfg(test)]
mod tests {
    use kitchen_telemetry::testing::Logs;
    use tokio::time::advance;

    use super::*;

    const POLL: Duration = Duration::from_millis(500);
    const HOUR: Duration = Duration::from_hours(1);

    /// Lets every worker try once per poll for this time. `works` says whether the database does,
    /// for a time since the start and the number of a worker.
    async fn poll(
        log: &OutageLog,
        workers: u32,
        time: Duration,
        works: impl Fn(Duration, u32) -> bool,
    ) {
        let start = Instant::now();
        while start.elapsed() < time {
            for worker in 0..workers {
                if works(start.elapsed(), worker) {
                    log.record_success();
                } else {
                    log.record_failure("checks", &StoreError::Busy);
                }
            }
            advance(POLL).await;
        }
    }

    #[track_caller]
    fn assert_line(line: &str, parts: &[&str]) {
        for part in parts {
            assert!(line.contains(part), "no {part} in: {line}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn logs_nothing_while_the_database_works() {
        let (logs, _guards) = Logs::collect();
        poll(&OutageLog::default(), 3, HOUR, |_, _| true).await;
        assert!(logs.lines().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn logs_a_long_outage_about_a_dozen_times_for_any_number_of_workers() {
        for workers in [1, 31] {
            let (logs, _guards) = Logs::collect();
            let log = OutageLog::default();
            log.record_failure("webhooks", &StoreError::Busy);
            let lines = logs.lines();
            assert_eq!(lines.len(), 1);
            assert_line(&lines[0], &["WARN", ": cannot take work", "webhooks"]);
            assert_line(&lines[0], &["too many writes are waiting"]);

            poll(&log, workers, HOUR, |_, _| false).await;
            let lines = logs.lines();
            assert_eq!(lines.len(), 11);
            let failures = format!("failures={}", 2 + 600 * workers);
            assert_line(&lines[0], &["WARN", "still cannot take work", "checks"]);
            assert_line(&lines[0], &["outage_seconds=300", &failures]);
            assert_line(&lines[10], &["outage_seconds=3300"]);

            poll(&log, workers, HOUR, |_, _| true).await;
            let lines = logs.lines();
            assert_eq!(lines.len(), 1);
            let failures = format!("failures={}", 1 + 7200 * workers);
            assert_line(&lines[0], &["INFO", "can take work again"]);
            assert_line(&lines[0], &["outage_seconds=3600", &failures]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_lasts_while_any_worker_fails() {
        let (logs, _guards) = Logs::collect();
        let log = OutageLog::default();
        poll(&log, 31, HOUR, |_, worker| worker != 0).await;
        let lines = logs.lines();
        assert_eq!(lines.len(), 12);
        assert!(lines.iter().all(|line| line.contains("cannot take work")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_flapping_database_is_one_outage() {
        let (logs, _guards) = Logs::collect();
        let log = OutageLog::default();
        let works = |time: Duration, _| time.as_secs() % 2 == 1;
        poll(&log, 31, HOUR, works).await;
        let lines = logs.lines();
        assert_eq!(lines.len(), 12);
        assert_line(
            &lines[11],
            &["still cannot take work", "outage_seconds=3300"],
        );

        poll(&log, 31, HOUR, |_, _| true).await;
        let lines = logs.lines();
        assert_eq!(lines.len(), 1);
        // It worked in the last second of the hour.
        assert_line(&lines[0], &["can take work again", "outage_seconds=3599"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_after_the_recovery_time_begins_a_new_outage() {
        let (logs, _guards) = Logs::collect();
        let log = OutageLog::default();
        log.record_failure("checks", &StoreError::Busy);
        assert_eq!(logs.lines().len(), 1);
        advance(Duration::from_secs(2)).await;
        log.record_success();
        advance(RECOVERY_TIME).await;
        // Every worker was busy, so nobody has noticed the end yet.
        log.record_failure("checks", &StoreError::Busy);
        let lines = logs.lines();
        assert_eq!(lines.len(), 2);
        assert_line(&lines[0], &["can take work again", "outage_seconds=2"]);
        assert_line(&lines[1], &[": cannot take work"]);
    }
}
