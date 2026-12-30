//! When a batch is tried again.

use std::time::Duration;

use crate::rate::vary;

const FIRST_WAIT: Duration = Duration::from_secs(5);
const LONGEST_WAIT: Duration = Duration::from_hours(6);

/// Spreads the tries over about 3 days.
const MAX_TRIES: u32 = 24;

/// The wait after this many tries that failed. `None` after about 3 days: then the batch has failed.
///
/// `retry_after` is the wait that the receiver asked for. It can only make the wait longer, up to the
/// longest one.
pub fn wait_after(tries: u32, retry_after: Option<Duration>) -> Option<Duration> {
    let wait = vary(backoff(tries)?);
    let asked = retry_after.unwrap_or_default().min(LONGEST_WAIT);
    Some(wait.max(asked))
}

fn backoff(tries: u32) -> Option<Duration> {
    if tries >= MAX_TRIES {
        return None;
    }
    let doublings = tries.saturating_sub(1);
    Some((FIRST_WAIT * 2_u32.pow(doublings)).min(LONGEST_WAIT))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_hours(1);

    #[test]
    fn waits_longer_after_each_try_for_about_three_days() {
        assert_eq!(backoff(1), Some(FIRST_WAIT));
        assert_eq!(backoff(2), Some(FIRST_WAIT * 2));
        assert_eq!(backoff(MAX_TRIES - 1), Some(LONGEST_WAIT));
        assert_eq!(backoff(MAX_TRIES), None);
        assert_eq!(backoff(u32::MAX), None);

        let total: Duration = (1..MAX_TRIES).filter_map(backoff).sum();
        assert!((HOUR * 70..HOUR * 74).contains(&total), "{total:?}");
    }

    #[test]
    fn a_receiver_can_only_ask_for_a_longer_wait() {
        assert!(wait_after(1, None).unwrap() < FIRST_WAIT * 2);
        assert_eq!(wait_after(1, Some(HOUR)), Some(HOUR));
        assert_eq!(wait_after(1, Some(HOUR * 100)), Some(LONGEST_WAIT));
        assert!(wait_after(MAX_TRIES - 1, Some(Duration::ZERO)).unwrap() > HOUR * 5);
        assert_eq!(wait_after(MAX_TRIES, Some(HOUR)), None);
    }

    #[test]
    fn batches_that_failed_together_come_back_apart() {
        let waits: Vec<_> = (0..10).map(|_| wait_after(5, None)).collect();
        assert!(waits.iter().any(|wait| *wait != waits[0]));
    }
}
