//! Limits of rate that cost one atomic operation, without a timer or a lock.

use std::{
    num::NonZeroU32,
    sync::atomic::{
        AtomicU32, AtomicU64,
        Ordering::{Acquire, Relaxed},
    },
    time::Duration,
};

use tokio::time::Instant;

/// Who uses a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Share {
    /// All of it. For urgent work.
    All,
    /// At most 90% of it, so that some is always left for urgent work.
    NotUrgent,
}

/// Allows a number of uses in a time.
pub struct Meter {
    start: Instant,
    /// The time that one use takes of the whole limit, in nanoseconds.
    each: u64,
    burst: u64,
    /// The nodes that share the limit.
    nodes: AtomicU32,
    /// When all uses so far would have ended one after another, in nanoseconds since the start.
    all: AtomicU64,
    /// The same for work that is not urgent, whose uses take longer.
    not_urgent: AtomicU64,
}

/// Uses that a meter counted.
#[derive(Debug)]
pub struct Taken {
    /// In nanoseconds since the start of the meter.
    at: u64,
    /// The time that one use took of the whole limit.
    each: u64,
    count: u32,
    share: Share,
}

impl Meter {
    /// After a pause, the uses of `burst` are allowed at once.
    pub fn new(limit: NonZeroU32, per: Duration, burst: Duration) -> Self {
        let (per, limit) = (nanoseconds(per), u64::from(limit.get()));
        // It is rounded up, because a use without any time would have no limit. The burst grows with it,
        // so that it has as many uses as before.
        let each = per.div_ceil(limit);
        let burst = burst.as_nanos() * u128::from(each * limit);
        let burst = burst.div_ceil(per.into());
        Self {
            start: Instant::now(),
            each,
            burst: burst.try_into().unwrap_or(u64::MAX),
            nodes: AtomicU32::new(1),
            all: AtomicU64::new(0),
            not_urgent: AtomicU64::new(0),
        }
    }

    /// Takes an equal part of the limit for each of these nodes.
    pub fn share_between(&self, nodes: u32) {
        self.nodes.store(nodes.max(1), Relaxed);
    }

    /// The time that one use takes of the limit, or of what work that is not urgent can have of it.
    pub fn each(&self, share: Share) -> Duration {
        let one = self.uses(1, share, 0);
        Duration::from_nanos(match share {
            Share::All => one.cost(),
            Share::NotUrgent => one.share_cost(),
        })
    }

    fn uses(&self, count: u32, share: Share, at: u64) -> Taken {
        Taken {
            at,
            each: self.each * u64::from(self.nodes.load(Relaxed)),
            count,
            share,
        }
    }

    /// Takes `count` uses, or tells when to ask again. A count that is larger than the burst waits
    /// until nothing else is left to wait for.
    pub fn take(&self, count: u32, share: Share, now: Instant) -> Result<Taken, Instant> {
        let at = nanoseconds(now.saturating_duration_since(self.start));
        let taken = self.uses(count, share, at);
        let allowed_at = |time| self.start + Duration::from_nanos(time);
        if share == Share::NotUrgent {
            self.advance(&self.not_urgent, taken.share_cost(), taken.at)
                .map_err(allowed_at)?;
        }
        if let Err(time) = self.advance(&self.all, taken.cost(), taken.at) {
            if share == Share::NotUrgent {
                self.take_back(&self.not_urgent, taken.share_cost(), taken.at);
            }
            return Err(allowed_at(time));
        }
        Ok(taken)
    }

    /// When the next use is allowed after others that wait for theirs. `urgent` of them use all of the
    /// limit. It counts nothing.
    pub fn allowed_after(
        &self,
        urgent: usize,
        others: usize,
        share: Share,
        now: Instant,
    ) -> Instant {
        let at = nanoseconds(now.saturating_duration_since(self.start));
        let next = self.uses(1, share, at);
        let time = |end: &AtomicU64, cost: u64, before: usize| {
            let end = end.load(Relaxed).max(next.at) + cost * before as u64;
            end.saturating_sub(self.burst.saturating_sub(cost))
        };
        let mut allowed_at = time(&self.all, next.cost(), urgent + others);
        if share == Share::NotUrgent {
            allowed_at = allowed_at.max(time(&self.not_urgent, next.share_cost(), others));
        }
        self.start + Duration::from_nanos(allowed_at)
    }

    /// For uses that did not happen. The time since they were taken is lost, because others could use
    /// it as if they had never been there.
    pub fn give_back(&self, taken: Taken) {
        if taken.share == Share::NotUrgent {
            self.take_back(&self.not_urgent, taken.share_cost(), taken.at);
        }
        self.take_back(&self.all, taken.cost(), taken.at);
    }

    fn take_back(&self, end: &AtomicU64, cost: u64, taken_at: u64) {
        let mut current = end.load(Acquire);
        loop {
            // The clock is read after `current`. A use that comes later makes the exchange fail.
            let since = nanoseconds(self.start.elapsed()).saturating_sub(taken_at);
            let next = current.saturating_sub(cost.saturating_sub(since));
            match end.compare_exchange_weak(current, next, Relaxed, Acquire) {
                Ok(_) => return,
                Err(changed) => current = changed,
            }
        }
    }

    fn advance(&self, end: &AtomicU64, cost: u64, now: u64) -> Result<(), u64> {
        let mut current = end.load(Relaxed);
        loop {
            let next = current.max(now) + cost;
            if current > now && next > now + self.burst {
                return Err(current.min(next - self.burst));
            }
            match end.compare_exchange_weak(current, next, Relaxed, Relaxed) {
                Ok(_) => return Ok(()),
                Err(changed) => current = changed,
            }
        }
    }
}

impl Taken {
    fn cost(&self) -> u64 {
        self.each * u64::from(self.count)
    }

    /// The same for the limit of [`Share::NotUrgent`].
    fn share_cost(&self) -> u64 {
        (self.each + self.each.div_ceil(9)) * u64::from(self.count)
    }
}

pub fn nanoseconds(duration: Duration) -> u64 {
    duration.as_nanos().try_into().unwrap_or(u64::MAX)
}

/// This time, changed by up to 10%, so that those who failed together do not try again together.
pub fn vary(duration: Duration) -> Duration {
    duration.mul_f64(0.9 + 0.2 * fastrand::f64())
}

#[cfg(test)]
mod tests {
    use std::iter::repeat_n;

    use tokio::time::advance;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn meter(limit: u32) -> Meter {
        Meter::new(NonZeroU32::new(limit).unwrap(), SECOND, SECOND)
    }

    /// Takes single uses for this time as soon as each is allowed.
    async fn uses(meter: &Meter, share: Share, time: Duration) -> u32 {
        let end = Instant::now() + time;
        let mut count = 0;
        while Instant::now() < end {
            match meter.take(1, share, Instant::now()) {
                Ok(_) => count += 1,
                Err(at) => advance(at - Instant::now()).await,
            }
        }
        count
    }

    #[tokio::test(start_paused = true)]
    async fn allows_a_burst_and_then_the_rate() {
        let meter = meter(100);
        // The burst, and then one each 10 ms before the end.
        assert_eq!(uses(&meter, Share::All, SECOND * 10).await, 100 + 999);
        advance(SECOND * 60).await;
        let burst = (0..1000).filter(|_| meter.take(1, Share::All, Instant::now()).is_ok());
        assert_eq!(burst.count(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_a_part_for_urgent_work() {
        let meter = meter(100);
        let others = uses(&meter, Share::NotUrgent, SECOND * 10).await;
        assert!((985..=991).contains(&others), "{others}");
        while meter.take(1, Share::NotUrgent, Instant::now()).is_ok() {}
        for _ in 0..9 {
            assert!(meter.take(1, Share::All, Instant::now()).is_ok());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_use_takes_nothing() {
        let meter = meter(10);
        while meter.take(1, Share::All, Instant::now()).is_ok() {}
        let before = meter.not_urgent.load(Relaxed);
        meter.take(1, Share::NotUrgent, Instant::now()).unwrap_err();
        assert_eq!(meter.not_urgent.load(Relaxed), before);
    }

    #[tokio::test(start_paused = true)]
    async fn allows_more_than_the_burst_only_after_a_pause() {
        let meter = meter(10);
        assert!(meter.take(50, Share::All, Instant::now()).is_ok());
        let at = meter.take(50, Share::All, Instant::now()).unwrap_err();
        assert_eq!(at - Instant::now(), SECOND * 5);
        advance(SECOND * 5).await;
        assert!(meter.take(50, Share::All, Instant::now()).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn nodes_share_the_limit() {
        let meter = meter(100);
        meter.share_between(4);
        assert_eq!(uses(&meter, Share::All, SECOND * 10).await, 25 + 249);
    }

    #[tokio::test(start_paused = true)]
    async fn allows_the_whole_limit_at_once() {
        for limit in [1, 3, 7, 60, 999, 1_000_000] {
            let meter = meter(limit);
            meter.take(limit - 1, Share::All, Instant::now()).unwrap();
            meter.take(1, Share::All, Instant::now()).unwrap();
            meter.take(1, Share::All, Instant::now()).unwrap_err();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn counts_single_uses_of_a_very_high_limit() {
        // One use takes 5 ns, or half of one.
        for limit in [200_000_000, 2_000_000_000] {
            let meter = meter(limit);
            meter.take(1, Share::NotUrgent, Instant::now()).unwrap();
            let [all, not_urgent] = [&meter.all, &meter.not_urgent].map(|end| end.load(Relaxed));
            assert!(0 < all && all < not_urgent, "{all} and {not_urgent}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn gives_back_only_what_nobody_could_use_meanwhile() {
        let meter = meter(10);
        meter.take(6, Share::All, Instant::now()).unwrap();
        let taken = meter.take(4, Share::All, Instant::now()).unwrap();
        meter.give_back(taken);
        meter.take(4, Share::All, Instant::now()).unwrap();
        meter.take(1, Share::All, Instant::now()).unwrap_err();
        advance(SECOND * 60).await;
        let taken = meter.take(10, Share::All, Instant::now()).unwrap();
        advance(SECOND).await;
        meter.take(10, Share::All, Instant::now()).unwrap();
        meter.give_back(taken);
        meter.take(1, Share::All, Instant::now()).unwrap_err();
    }

    /// Others must not get more than from a meter that never counted these uses.
    #[tokio::test(start_paused = true)]
    async fn gives_nothing_back_that_was_used() {
        const PAUSES: [u64; 7] = [0, 0, 1, 5, 50, 300, 1_500];
        for seed in 0..1_000 {
            let mut random = fastrand::Rng::with_seed(seed);
            let meter = meter(10);
            // The time, the count and the share of each use, without those that were given back.
            let mut uses = Vec::new();
            let mut open = Vec::new();
            for _ in 0..40 {
                advance(Duration::from_millis(*random.choice(&PAUSES).unwrap())).await;
                if !open.is_empty() && random.u8(..10) < 4 {
                    let (position, taken): (usize, Taken) =
                        open.swap_remove(random.usize(..open.len()));
                    uses[position] = None;
                    meter.give_back(taken);
                } else {
                    let share = [Share::All, Share::NotUrgent][random.usize(..2)];
                    let taken = meter.take(random.u32(1..=15), share, Instant::now());
                    if let Ok(taken) = taken {
                        let position = uses.len();
                        uses.push(Some((taken.at, taken.count, share)));
                        open.push((position, taken));
                    }
                }
                let now = nanoseconds(meter.start.elapsed());
                let other = self::meter(10);
                for (at, count, share) in uses.iter().flatten() {
                    let at = other.start + Duration::from_nanos(*at);
                    let taken = other.take(*count, *share, at);
                    assert!(taken.is_ok(), "seed {seed}");
                }
                for (end, other) in [
                    (&meter.all, &other.all),
                    (&meter.not_urgent, &other.not_urgent),
                ] {
                    let [end, other] = [end, other].map(|end| end.load(Relaxed).max(now));
                    assert!(end >= other, "seed {seed}: {end} is before {other}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tells_when_the_next_one_is_allowed_behind_others() {
        for (used, urgent, others) in [(0, 0, 0), (5, 0, 0), (8, 3, 0), (10, 2, 7), (10, 25, 3)] {
            let meter = meter(10);
            for _ in 0..used {
                let _ = meter.take(1, Share::NotUrgent, Instant::now());
            }
            advance(SECOND / 20).await;
            let start = Instant::now();
            let expected = meter.allowed_after(urgent, others, Share::NotUrgent, start);
            let queue = repeat_n(Share::All, urgent).chain(repeat_n(Share::NotUrgent, others + 1));
            for share in queue {
                while let Err(until) = meter.take(1, share, Instant::now()) {
                    advance(until - Instant::now()).await;
                }
            }
            let expected = (expected - start).as_secs_f64();
            let waited = start.elapsed().as_secs_f64();
            assert!((expected - waited).abs() < 0.005, "{expected} {waited}");
        }
    }

    #[test]
    fn varies_a_time_by_a_tenth() {
        for _ in 0..1000 {
            let varied = vary(SECOND);
            assert!(varied >= SECOND * 9 / 10 && varied <= SECOND * 11 / 10);
        }
    }
}
