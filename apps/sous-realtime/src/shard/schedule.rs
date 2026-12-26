use std::{
    cell::Cell,
    collections::VecDeque,
    rc::Rc,
    time::{Duration, Instant},
};

use super::connection::Connection;

/// The connections that have to be written to, in the order in which they get their turn.
pub struct Schedule {
    start: Instant,
    ready: VecDeque<Rc<Connection>>,
    /// Those whose [`Pace`] does not allow a write yet.
    resting: VecDeque<Rc<Connection>>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            ready: VecDeque::new(),
            resting: VecDeque::new(),
        }
    }
}

impl Schedule {
    pub fn now(&self) -> Moment {
        Moment(self.start.elapsed().as_micros() as u32)
    }

    /// Adds a connection, unless it already waits for its turn.
    pub fn add(&mut self, connection: &Rc<Connection>, now: Moment) {
        if connection.is_scheduled.replace(true) {
            return;
        }
        if connection.pace.rest(now).is_zero() {
            self.ready.push_back(Rc::clone(connection));
        } else {
            self.resting.push_back(Rc::clone(connection));
        }
    }

    /// Counts a write that the caller then makes at once. If the connection has to rest, it is
    /// added instead, and the result is `false`.
    pub fn count_or_add(&mut self, connection: &Rc<Connection>) -> bool {
        let now = self.now();
        if connection.pace.rest(now).is_zero() {
            connection.pace.count(now);
            return true;
        }
        self.add(connection, now);
        false
    }

    /// Takes the next connection, which the caller then writes to.
    pub fn next(&mut self, now: Moment) -> Option<Rc<Connection>> {
        // Those that have rested join the others, of whom there may always be some.
        let has_rested = |connection: &mut Rc<Connection>| connection.pace.rest(now).is_zero();
        while let Some(connection) = self.resting.pop_front_if(has_rested) {
            self.ready.push_back(connection);
        }
        let connection = self.ready.pop_front()?;
        connection.is_scheduled.set(false);
        connection.pace.count(now);
        Some(connection)
    }

    /// The time until [`Self::next`] returns a connection, if any is waiting.
    pub fn wait(&self) -> Option<Duration> {
        if !self.ready.is_empty() {
            return Some(Duration::ZERO);
        }
        let first = self.resting.front()?;
        Some(first.pace.rest(self.now()))
    }
}

/// Microseconds since the start of a shard. They start again after 71 minutes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moment(u32);

/// Limits how often a client is written to, so that messages that follow each other closely share
/// a write.
#[derive(Debug, Default)]
pub struct Pace {
    /// When all writes so far would have ended if each took [`Self::INTERVAL`].
    end: Cell<Moment>,
}

impl Pace {
    /// The mean time between two writes, in microseconds. A longer one saves more CPU time, but
    /// delays the messages of busy clients.
    const INTERVAL: u32 = 2000;

    /// How far the writes may be ahead. A few in a row, such as a reply and the publication that
    /// it caused, need no rest.
    const LEEWAY: u32 = 3 * Self::INTERVAL;

    fn rest(&self, now: Moment) -> Duration {
        Duration::from_micros(self.ahead(now).saturating_sub(Self::LEEWAY).into())
    }

    fn count(&self, now: Moment) {
        // While others keep the shard busy, a client may be written to without its rest.
        let ahead = self.ahead(now).min(Self::LEEWAY);
        let end = now.0.wrapping_add(ahead + Self::INTERVAL);
        self.end.set(Moment(end));
    }

    fn ahead(&self, now: Moment) -> u32 {
        let ahead = self.end.get().0.wrapping_sub(now.0);
        // More is not possible, so the end is in the past.
        if ahead > Self::LEEWAY + Self::INTERVAL {
            0
        } else {
            ahead
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        super::tests::{run_on_a_shard, sockets},
        *,
    };
    use crate::{backend::ClientHeaders, frame::Wire, shard::connection::Link};

    #[test]
    fn a_connection_that_has_rested_gets_its_turn_among_busy_ones() {
        run_on_a_shard(async {
            let mut sockets = [sockets().await.0, sockets().await.0].into_iter();
            let mut connection = || {
                let (_, writer) = sockets.next().unwrap().into_split();
                let link = Link::Socket(writer);
                let wire = Wire::WebSocketJson;
                Rc::new(Connection::new(
                    link,
                    wire,
                    ClientHeaders::default(),
                    0,
                    1024,
                    Arc::default(),
                ))
            };
            let (busy, rested) = (connection(), connection());
            let mut schedule = Schedule::default();
            while schedule.count_or_add(&rested) {}
            let later = Moment(schedule.now().0 + 2 * Pace::INTERVAL);
            schedule.add(&busy, later);
            assert!(Rc::ptr_eq(&schedule.next(later).unwrap(), &busy));
            schedule.add(&busy, later);
            assert!(Rc::ptr_eq(&schedule.next(later).unwrap(), &rested));
        });
    }

    #[test]
    fn a_write_without_the_rest_before_it_does_not_end_the_rest() {
        let now = Moment(5_000_000);
        let pace = Pace::default();
        for _ in 0..4 {
            pace.count(now);
        }
        for _ in 0..10 {
            pace.count(now);
            assert_eq!(pace.rest(now), Duration::from_millis(2));
        }
    }

    #[test]
    fn a_client_rests_only_after_several_writes_in_a_row() {
        // Also when the clock starts again.
        for start in [0, 5_000_000, u32::MAX - 2500] {
            let at = |micros: u32| Moment(start.wrapping_add(micros));
            let pace = Pace {
                end: Cell::new(at(0)),
            };
            for _ in 0..4 {
                assert_eq!(pace.rest(at(0)), Duration::ZERO, "{start}");
                pace.count(at(0));
            }
            assert_eq!(pace.rest(at(0)), Duration::from_millis(2), "{start}");
            assert_eq!(pace.rest(at(400)), Duration::from_micros(1600), "{start}");

            // From then on, one for each interval.
            for write in 1..10 {
                let now = at(write * 2000);
                assert_eq!(pace.rest(now), Duration::ZERO, "{start}");
                pace.count(now);
                assert_eq!(pace.rest(now), Duration::from_millis(2), "{start}");
            }
            for later in [20_000, u32::MAX / 2, u32::MAX - 10_000] {
                assert_eq!(pace.rest(at(later)), Duration::ZERO, "{start}");
            }
        }
    }
}
