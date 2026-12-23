//! Limits how often something happens.

use std::{
    num::NonZeroU32,
    sync::Mutex,
    time::{Duration, Instant},
};

/// One permit, in units of which a nanosecond brings `per_second`. Counting in these units
/// keeps the arithmetic exact.
const PERMIT: u64 = 1_000_000_000;

/// Hands out permits at a steady rate, and up to one second's worth of unused ones at once.
#[derive(Debug)]
pub struct RateLimiter {
    per_second: u32,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    available: u64,
    updated_at: Instant,
}

impl RateLimiter {
    pub fn new(per_second: NonZeroU32) -> Self {
        let per_second = per_second.get();
        Self {
            per_second,
            state: Mutex::new(State {
                available: capacity(per_second),
                updated_at: Instant::now(),
            }),
        }
    }

    /// How many permits there are now.
    pub fn available(&self) -> u32 {
        self.with_available(Instant::now(), |available| whole_permits(*available))
    }

    /// Uses up to `max` permits and returns how many there were.
    pub fn take(&self, max: u32) -> u32 {
        self.take_at(Instant::now(), max)
    }

    /// The time until the next permit.
    pub fn retry_after(&self) -> Duration {
        self.retry_after_at(Instant::now())
    }

    fn take_at(&self, now: Instant, max: u32) -> u32 {
        self.with_available(now, |available| {
            let taken = max.min(whole_permits(*available));
            *available -= u64::from(taken) * PERMIT;
            taken
        })
    }

    fn retry_after_at(&self, now: Instant) -> Duration {
        self.with_available(now, |available| {
            let missing = PERMIT.saturating_sub(*available);
            Duration::from_nanos(missing.div_ceil(self.per_second.into()))
        })
    }

    fn with_available<T>(&self, now: Instant, use_available: impl FnOnce(&mut u64) -> T) -> T {
        let mut state = self.state.lock().expect("no panic while locked");
        // Threads can arrive here in another order than they read the clock.
        let elapsed = now.saturating_duration_since(state.updated_at);
        let elapsed = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        state.available = elapsed
            .saturating_mul(self.per_second.into())
            .saturating_add(state.available)
            .min(capacity(self.per_second));
        state.updated_at = state.updated_at.max(now);
        use_available(&mut state.available)
    }
}

fn whole_permits(available: u64) -> u32 {
    u32::try_from(available / PERMIT).expect("at most the permits of one second")
}

fn capacity(per_second: u32) -> u64 {
    u64::from(per_second) * PERMIT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(per_second: u32) -> RateLimiter {
        RateLimiter::new(per_second.try_into().unwrap())
    }

    #[test]
    fn allows_one_second_of_burst_and_then_the_rate() {
        let limiter = limiter(50);
        let start = Instant::now();
        assert_eq!(limiter.take_at(start, 20), 20);
        assert_eq!(limiter.take_at(start, 100), 30);
        assert_eq!(limiter.take_at(start, 1), 0);
        assert_eq!(limiter.take_at(start + Duration::from_millis(100), 100), 5);
        assert_eq!(limiter.take_at(start + Duration::from_secs(3600), 100), 50);
    }

    #[test]
    fn tells_exactly_when_the_next_permit_comes() {
        for per_second in [1, 3, 7, 70_000, u32::MAX] {
            let limiter = limiter(per_second);
            let start = Instant::now();
            assert_eq!(limiter.retry_after_at(start), Duration::ZERO);
            assert_eq!(limiter.take_at(start, u32::MAX), per_second);
            let next = start + limiter.retry_after_at(start);
            assert_eq!(limiter.take_at(next - Duration::from_nanos(1), 1), 0);
            assert_eq!(limiter.take_at(next, 1), 1);
        }
    }

    #[test]
    fn ignores_a_clock_reading_from_before_the_last_one() {
        let limiter = limiter(10);
        let start = Instant::now() + Duration::from_secs(1);
        assert_eq!(limiter.take_at(start, 10), 10);
        assert_eq!(limiter.take_at(start - Duration::from_millis(500), 10), 0);
        assert_eq!(limiter.take_at(start + Duration::from_millis(500), 10), 5);
    }

    #[test]
    fn shares_the_permits_between_threads() {
        let limiter = limiter(1000);
        let now = Instant::now();
        let taken: u32 = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| (0..500).map(|_| limiter.take_at(now, 1)).sum::<u32>()))
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert_eq!(taken, 1000);
    }
}
