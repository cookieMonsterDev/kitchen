//! Tells the owner of an app about problems of its providers that a person has to solve.

use std::{collections::HashMap, panic::AssertUnwindSafe, time::Duration};

use futures_util::FutureExt;
use tokio::time::sleep;
use tracing::{error, info, warn};

use super::{Dispatcher, Records, clock::Time, outbox::TargetNews};
use crate::{
    providers::{AlertChange, AlertWindow, AnswerCounts, TargetKey},
    store::{Alert, StoreError},
};

const INTERVAL: Duration = Duration::from_secs(1);

/// How often to look for problems that are over, in intervals.
const CHECK_EVERY: u32 = 60;

/// Changes that wait for the database. After more of them, the oldest are forgotten. A problem that
/// lasts is told again.
const MAX_WAITING: usize = 100;

enum Change {
    Began(Alert),
    Ended(Alert),
}

impl Change {
    /// It would fail each time, and the others would wait for it.
    fn log_mistake(&self) {
        let (Self::Began(alert) | Self::Ended(alert)) = self;
        let (key, reason) = (&alert.target, alert.reason);
        let provider = key.provider.name();
        error!(app = %key.app, provider, %reason, "sous-push made a mistake with an alert, so it is lost");
    }
}

impl<R: Records> Dispatcher<R> {
    /// Counts the answers of all targets.
    pub(super) async fn watch_for_alerts(&self) {
        let mut windows = HashMap::<TargetKey, AlertWindow>::new();
        let mut waiting = Vec::new();
        let mut turns = 0_u32;
        loop {
            sleep(INTERVAL).await;
            turns = turns.wrapping_add(1);
            let is_check = turns.is_multiple_of(CHECK_EVERY);
            let targets = self.targets.all();
            if is_check {
                let is_open = |key: &TargetKey| targets.iter().any(|target| target.key() == key);
                windows.retain(|key, _| is_open(key));
            }
            for target in targets {
                let news = target.news();
                if news.is_empty() && !is_check {
                    continue;
                }
                let window = windows.entry(target.key().clone()).or_default();
                waiting.extend(changes_of(window, &news, is_check, target.key()));
            }
            let too_many = waiting.len().saturating_sub(MAX_WAITING);
            waiting.drain(..too_many);
            let told = self.tell_changes(&waiting).await;
            waiting.drain(..told);
        }
    }

    /// Returns how many need no other try.
    async fn tell_changes(&self, changes: &[Change]) -> usize {
        for (position, change) in changes.iter().enumerate() {
            let told = AssertUnwindSafe(self.tell_change(change)).catch_unwind();
            match told.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) if error.is_hopeless() => {
                    warn!(%error, "a call to the database can never succeed");
                    change.log_mistake();
                }
                Ok(Err(error)) => {
                    self.database_outages.record_failure(&error);
                    return position;
                }
                Err(_) => change.log_mistake(),
            }
        }
        changes.len()
    }

    async fn tell_change(&self, change: &Change) -> Result<(), StoreError> {
        // The origin of a push service would tell about the devices, so it is not in the log.
        match change {
            Change::Began(alert) => {
                if self.records.alert(alert.clone()).await? {
                    let (key, reason) = (&alert.target, alert.reason);
                    let provider = key.provider.name();
                    let sentence = reason.sentence();
                    warn!(app = %key.app, provider, %reason, "{sentence}");
                }
            }
            Change::Ended(alert) => {
                if self.records.recover(alert.clone()).await? {
                    let (key, reason) = (&alert.target, alert.reason);
                    let provider = key.provider.name();
                    info!(app = %key.app, provider, %reason, "the problem is over");
                }
            }
        }
        Ok(())
    }
}

fn changes_of(
    window: &mut AlertWindow,
    news: &TargetNews,
    is_check: bool,
    target: &TargetKey,
) -> Vec<Change> {
    let at = Time::now().millis;
    let mut changes = Vec::new();
    if news.answers != AnswerCounts::default() {
        changes.extend(window.record(&news.answers, at));
    }
    let pauses = news.problems.iter();
    changes.extend(pauses.filter_map(|reason| window.record_pause(*reason, at)));
    if is_check {
        changes.extend(window.check(at));
    }
    let alert = |reason, count| Alert {
        target: target.clone(),
        reason,
        count,
        at,
    };
    let changes = changes.into_iter().map(|change| match change {
        AlertChange::Raised { reason, count } => Change::Began(alert(reason, count)),
        AlertChange::Recovered { reason } => Change::Ended(alert(reason, 0)),
    });
    changes.collect()
}
