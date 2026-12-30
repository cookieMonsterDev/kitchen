//! Logs an outage once, however many parts of the node notice it.

use std::{
    fmt::Display,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use tokio::time::Instant;
use tracing::{info, warn};

use crate::locks;

/// How often an outage that lasts is logged again.
const REMINDER_INTERVAL: Duration = Duration::from_mins(5);

/// How long nothing may fail until an outage is over. It keeps what fails again and again from
/// starting an outage each time.
const RECOVERY_TIME: Duration = Duration::from_secs(30);

/// One for the database, for each webhook and for each target.
pub struct OutageLog {
    /// What fails, for the log.
    subject: String,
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
    pub fn new(subject: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            current: Mutex::default(),
        }
    }

    /// The error must not have an address, a user or a secret.
    pub fn record_failure(&self, error: &dyn Display) {
        let mut current = self.lock();
        let now = Instant::now();
        self.end_if_over(&mut current, now);
        let subject = &self.subject;
        let Some(outage) = &mut *current else {
            warn!(subject, %error, "an outage began");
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
                subject,
                %error,
                outage_seconds = (now - outage.began_at).as_secs(),
                failures = outage.failures,
                "the outage lasts"
            );
        }
    }

    pub fn record_success(&self) {
        let mut current = self.lock();
        let now = Instant::now();
        if let Some(outage) = &mut *current {
            outage.recovered_at.get_or_insert(now);
        }
        self.end_if_over(&mut current, now);
    }

    /// Only the next report notices the end. That is soon enough without a task that waits for it.
    fn end_if_over(&self, current: &mut Option<Outage>, now: Instant) {
        let recovered_at = current.as_ref().and_then(|outage| outage.recovered_at);
        let Some(recovered_at) = recovered_at.filter(|time| now - *time >= RECOVERY_TIME) else {
            return;
        };
        if let Some(outage) = current.take() {
            info!(
                subject = self.subject,
                outage_seconds = (recovered_at - outage.began_at).as_secs(),
                failures = outage.failures,
                "the outage is over"
            );
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Outage>> {
        locks::lock(&self.current)
    }
}

#[cfg(test)]
mod tests {
    use kitchen_telemetry::testing::Logs;
    use tokio::time::advance;

    use super::*;

    const POLL: Duration = Duration::from_millis(500);
    const HOUR: Duration = Duration::from_hours(1);

    async fn poll(log: &OutageLog, time: Duration, works: impl Fn(Duration) -> bool) {
        let start = Instant::now();
        while start.elapsed() < time {
            if works(start.elapsed()) {
                log.record_success();
            } else {
                log.record_failure(&"refused");
            }
            advance(POLL).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn logs_nothing_while_all_works() {
        let (logs, _guards) = Logs::collect();
        poll(&OutageLog::new("the database"), HOUR, |_| true).await;
        assert!(logs.lines().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn logs_the_start_the_end_and_a_reminder_now_and_then() {
        let (logs, _guards) = Logs::collect();
        let log = OutageLog::new("the database");
        poll(&log, HOUR, |_| false).await;
        let lines = logs.lines();
        assert_eq!(lines.len(), 12);
        assert!(lines[0].contains("an outage began"), "{}", lines[0]);
        assert!(lines[0].contains("the database") && lines[0].contains("refused"));
        assert!(lines[11].contains("the outage lasts"), "{}", lines[11]);

        poll(&log, HOUR, |_| true).await;
        let lines = logs.lines();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("the outage is over"), "{}", lines[0]);
        assert!(lines[0].contains("failures=7200"), "{}", lines[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn what_fails_again_and_again_is_one_outage() {
        let (logs, _guards) = Logs::collect();
        let log = OutageLog::new("the webhook main");
        poll(&log, HOUR, |time| time.as_secs() % 2 == 1).await;
        let lines = logs.lines();
        let is_reminder = |line: &String| line.contains("the outage lasts");
        assert!(lines[1..].iter().all(is_reminder), "{lines:?}");
    }
}
