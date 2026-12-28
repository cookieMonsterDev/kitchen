use std::time::Duration;

/// How exact the timers are.
pub const TICK: Duration = Duration::from_millis(250);

/// The ticks that the wheel can look ahead. A later timer goes around more than once.
const SLOTS: usize = 128;

/// The timers of all connections, in a wheel of slots.
///
/// A timer of the runtime for each connection would need several times the memory.
pub struct Timers {
    slots: Vec<Vec<Timer>>,
    now: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timer {
    /// The place of the connection on its shard.
    pub place: usize,
    /// The tick that ends it.
    pub due: u64,
    pub purpose: Purpose,
}

/// A connection has at most one timer for each purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// The next ping, or the deadline of the client for `connect` or for its answer to a ping.
    Liveness,
    /// The connection or one of its subscriptions may have expired.
    Expiry,
}

impl Default for Timers {
    fn default() -> Self {
        Self {
            slots: vec![Vec::new(); SLOTS],
            now: 0,
        }
    }
}

impl Timers {
    /// The tick that ends a timer of this length.
    pub fn due(&self, after: Duration) -> u64 {
        let ticks = after.as_millis().div_ceil(TICK.as_millis()).max(1);
        self.now + u64::try_from(ticks).unwrap_or(u64::from(u32::MAX))
    }

    /// Returns the tick at which the timer is due.
    pub fn set(&mut self, place: usize, purpose: Purpose, after: Duration) -> u64 {
        let timer = Timer {
            place,
            due: self.due(after),
            purpose,
        };
        let slot = self.slot(timer.due);
        self.slots[slot].push(timer);
        timer.due
    }

    /// Moves on by one tick, and returns the timers that are now due.
    pub fn advance(&mut self) -> Vec<Timer> {
        self.now += 1;
        let slot = self.slot(self.now);
        let due = self.slots[slot].extract_if(.., |timer| timer.due <= self.now);
        due.collect()
    }

    fn slot(&self, tick: u64) -> usize {
        (tick % self.slots.len() as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticks_until_due(after: Duration) -> usize {
        let mut timers = Timers::default();
        for _ in 0..SLOTS / 2 {
            assert!(timers.advance().is_empty());
        }
        timers.set(7, Purpose::Liveness, after);
        (1..)
            .find(|_| !timers.advance().is_empty())
            .expect("the timer becomes due")
    }

    #[test]
    fn a_timer_is_due_after_its_time() {
        assert_eq!(ticks_until_due(Duration::ZERO), 1);
        assert_eq!(ticks_until_due(TICK), 1);
        assert_eq!(ticks_until_due(TICK + Duration::from_millis(1)), 2);
        assert_eq!(ticks_until_due(TICK * SLOTS as u32), SLOTS);
        assert_eq!(ticks_until_due(TICK * 1000), 1000);
    }
}
