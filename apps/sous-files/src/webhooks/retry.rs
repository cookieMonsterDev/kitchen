//! When to try a delivery again.

use std::{ops::RangeInclusive, time::Duration};

use jiff::{Timestamp, fmt::rfc2822::DateTimeParser};

const FIRST_DELAY: Duration = Duration::from_secs(5);
const LARGEST_DELAY: Duration = Duration::from_secs(6 * 60 * 60);

/// Spreads the tries over about three days.
pub const MAX_TRIES: u32 = 24;

/// Keeps events that failed together from returning together.
const JITTER: RangeInclusive<f64> = 0.9..=1.1;

/// The wait after a failed try, counting from 1. `None` ends the series.
///
/// `requested` is the wait that the receiver asked for. It can only lengthen the wait.
pub fn delay_after(tries: u32, requested: Option<Duration>) -> Option<Duration> {
    let delay = backoff(tries)?.mul_f64(rand::random_range(JITTER));
    let requested = requested.unwrap_or_default().min(LARGEST_DELAY);
    Some(delay.max(requested))
}

fn backoff(tries: u32) -> Option<Duration> {
    if tries >= MAX_TRIES {
        return None;
    }
    let doublings = tries.saturating_sub(1);
    Some((FIRST_DELAY * 2_u32.pow(doublings)).min(LARGEST_DELAY))
}

/// Reads a `Retry-After` header, which holds seconds or a date.
pub fn parse_retry_after(value: &str, now: Timestamp) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = DateTimeParser::new().parse_timestamp(value).ok()?;
    Duration::try_from(date.duration_since(now)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);

    #[test]
    fn backs_off_for_about_three_days() {
        assert_eq!(backoff(1), Some(FIRST_DELAY));
        assert_eq!(backoff(2), Some(FIRST_DELAY * 2));
        assert_eq!(backoff(MAX_TRIES - 1), Some(LARGEST_DELAY));
        assert_eq!(backoff(MAX_TRIES), None);
        assert_eq!(backoff(MAX_TRIES + 1), None);

        let total: Duration = (1..MAX_TRIES).filter_map(backoff).sum();
        assert!((HOUR * 70..HOUR * 74).contains(&total), "{total:?}");
    }

    #[test]
    fn waits_longer_when_the_receiver_asks_for_it() {
        assert!(delay_after(1, None).unwrap() < FIRST_DELAY * 2);
        assert_eq!(delay_after(1, Some(HOUR)), Some(HOUR));
        assert_eq!(delay_after(1, Some(HOUR * 100)), Some(LARGEST_DELAY));
        assert!(delay_after(MAX_TRIES - 1, Some(Duration::ZERO)).unwrap() > HOUR * 5);
        assert_eq!(delay_after(MAX_TRIES, Some(HOUR)), None);
    }

    #[test]
    fn reads_seconds_and_dates() {
        let now = "2026-10-21T07:28:00Z".parse().unwrap();
        let parse = |value| parse_retry_after(value, now);
        assert_eq!(parse("120"), Some(Duration::from_secs(120)));
        assert_eq!(parse("Wed, 21 Oct 2026 08:28:00 GMT"), Some(HOUR));
        assert_eq!(parse("Wed, 21 Oct 2026 06:28:00 GMT"), None);
        assert_eq!(parse("soon"), None);
        assert_eq!(parse("-1"), None);
    }
}
