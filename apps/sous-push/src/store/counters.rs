//! User frequency-limit and grouping counters (S2, Phase 3E).

use std::collections::HashMap;

use super::{Store, StoreError};
use crate::model::{AppName, Lane, Millis};

/// One counter row in `user_counters`, shared by frequency limits (`limit:<name>`) and grouping
/// windows (`group:<name>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counter {
    pub window_start: Millis,
    pub count: u32,
    /// Message or campaign ID that counted last, so a repeat after a crash counts once.
    pub last_source: Option<[u8; 16]>,
}

/// One update (or read-only preview when `add == 0`) of a user counter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CounterAsk {
    pub app: AppName,
    pub user: Box<str>,
    /// Counter key: `"limit:<name>"` or `"group:<name>"`.
    pub name: Box<str>,
    /// Length of the rolling window in milliseconds.
    pub period_ms: Millis,
    /// How many to add (`0` for preview / read-only).
    pub add: u32,
    /// Message or campaign ID so repeats do not count twice.
    pub source: Option<[u8; 16]>,
}

impl Counter {
    /// Applies the counter window rule in pure Rust: starts a fresh window when the previous one
    /// has expired, ignores a repeat of the same `source`, and otherwise adds `add` to `count`.
    /// Preview uses this on read-only rows, and Phase 3E tests compare it against `COUNT_USERS`.
    pub fn after(
        current: Option<Self>,
        period_ms: Millis,
        add: u32,
        source: Option<[u8; 16]>,
        now: Millis,
    ) -> Self {
        match current {
            Some(counter) if now - counter.window_start < period_ms => {
                if source.is_some() && counter.last_source == source {
                    return counter;
                }
                Self {
                    window_start: counter.window_start,
                    count: counter.count.saturating_add(add),
                    last_source: if add > 0 { source } else { counter.last_source },
                }
            }
            _ => Self {
                window_start: now,
                count: add,
                last_source: if add > 0 { source } else { None },
            },
        }
    }
}

/// Counters keyed by `(app, user, counter_name)`.
pub type LoadedCounters = HashMap<(AppName, Box<str>, Box<str>), Counter>;

impl Store {
    /// Updates or reads user counters for a batch of recipients. Stub until Phase 3E.
    pub async fn count_users(
        &self,
        _lane: Lane,
        _asks: &[CounterAsk],
        _now: Millis,
    ) -> Result<LoadedCounters, StoreError> {
        Ok(HashMap::new())
    }
}

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, super::sql::Sql)] = &[];

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Millis = 3_600_000;
    const NOW: Millis = 1_798_538_400_000;

    #[test]
    fn counter_starts_new_window_when_absent_or_expired() {
        let first = Counter::after(None, HOUR, 1, Some([1; 16]), NOW);
        assert_eq!(
            first,
            Counter {
                window_start: NOW,
                count: 1,
                last_source: Some([1; 16]),
            }
        );

        let expired = Counter::after(Some(first), HOUR, 1, Some([2; 16]), NOW + HOUR);
        assert_eq!(
            expired,
            Counter {
                window_start: NOW + HOUR,
                count: 1,
                last_source: Some([2; 16]),
            }
        );
    }

    #[test]
    fn counter_increments_within_window_and_deduplicates_source() {
        let first = Counter::after(None, HOUR, 1, Some([1; 16]), NOW);
        let repeated = Counter::after(Some(first), HOUR, 1, Some([1; 16]), NOW + 500);
        assert_eq!(repeated, first);

        let next = Counter::after(Some(first), HOUR, 2, Some([2; 16]), NOW + HOUR - 1);
        assert_eq!(
            next,
            Counter {
                window_start: NOW,
                count: 3,
                last_source: Some([2; 16]),
            }
        );

        // Preview (add = 0) does not overwrite last_source or count.
        let preview = Counter::after(Some(next), HOUR, 0, Some([3; 16]), NOW + HOUR - 1);
        assert_eq!(preview, next);
    }
}
