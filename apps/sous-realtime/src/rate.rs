use std::{
    num::NonZeroU32,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};

/// Counts how fast something is used, for a limit per second.
///
/// It holds when all uses so far would have ended, in nanoseconds, if each took its share of a
/// second. After a pause, a second's worth can be used at once.
#[derive(Debug, Default)]
pub struct Meter(AtomicU64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Allowed,
    /// The limit is exceeded, so this use must be refused.
    TooFast,
    /// Refusals did not make it slower.
    Relentless,
}

impl Meter {
    const SECOND: u64 = Duration::from_secs(1).as_nanos() as u64;

    /// Counts one use, `now` nanoseconds after a start that never changes.
    pub fn count(&self, now: u64, limit: NonZeroU32) -> Verdict {
        let share = Self::SECOND / u64::from(limit.get());
        // Refused uses also count, but only so far that a client can always recover.
        let count = |end: u64| (end.max(now) + share).min(now + 3 * Self::SECOND);
        let ahead = count(self.0.update(Relaxed, Relaxed, count)) - now;
        if ahead <= Self::SECOND {
            Verdict::Allowed
        } else if ahead <= 2 * Self::SECOND {
            Verdict::TooFast
        } else {
            Verdict::Relentless
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: NonZeroU32 = NonZeroU32::new(10).unwrap();

    /// The verdicts on a number of uses at the same time.
    fn count(meter: &Meter, millis: u64, uses: usize) -> Vec<Verdict> {
        let now = millis * 1_000_000;
        (0..uses).map(|_| meter.count(now, LIMIT)).collect()
    }

    #[test]
    fn allows_the_limit_in_each_second() {
        let meter = Meter::default();
        assert_eq!(count(&meter, 5000, 10), [Verdict::Allowed; 10]);
        assert_eq!(count(&meter, 5099, 1), [Verdict::TooFast]);
        // That one also counted.
        assert_eq!(count(&meter, 5199, 1), [Verdict::TooFast]);
        assert_eq!(count(&meter, 5400, 1), [Verdict::Allowed]);
        for use_number in 0..100 {
            let verdict = count(&meter, 6000 + use_number * 100, 1);
            assert_eq!(verdict, [Verdict::Allowed]);
        }
    }

    #[test]
    fn notices_who_goes_on_after_refusals() {
        let meter = Meter::default();
        let verdicts = count(&meter, 0, 1000);
        assert_eq!(verdicts[10..20], [Verdict::TooFast; 10]);
        assert_eq!(verdicts[20..], [Verdict::Relentless; 980]);
        // Two seconds later it can start again.
        assert_eq!(count(&meter, 2200, 1), [Verdict::Allowed]);
    }
}
