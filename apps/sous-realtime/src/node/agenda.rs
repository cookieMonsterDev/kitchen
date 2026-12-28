//! Does what is due in a table with [`Stripes`] at its time.

use std::{collections::BTreeSet, time::Duration};

use tokio::{
    sync::Notify,
    task::yield_now,
    time::{Instant, sleep, timeout_at},
};

use super::stripes::Stripes;

/// How long changes are collected before one message tells about them.
pub const WINDOW: Duration = Duration::from_millis(100);

/// The least time between two looks at the whole table, so how late something can be.
const PAUSE: Duration = Duration::from_millis(50);

/// What will be due in one stripe.
pub struct Agenda<T>(BTreeSet<(Instant, T)>);

impl<T> Default for Agenda<T> {
    fn default() -> Self {
        Self(BTreeSet::new())
    }
}

impl<T: Ord> Agenda<T> {
    /// The [`Clock`] has to be woken after that, unless this is a visit of it.
    pub fn add(&mut self, due: Instant, chore: T) {
        self.0.insert((due, chore));
    }

    pub fn remove(&mut self, due: Instant, chore: T) {
        self.0.remove(&(due, chore));
    }

    pub fn take_due(&mut self, now: Instant) -> Option<T> {
        if self.next()? > now {
            return None;
        }
        self.0.pop_first().map(|(_, chore)| chore)
    }

    pub fn next(&self) -> Option<Instant> {
        self.0.first().map(|(due, _)| *due)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// Visits the stripes when something is due there, and sleeps while there is nothing.
#[derive(Default)]
pub struct Clock(Notify);

impl Clock {
    /// Says that something may be due earlier than everything else.
    pub fn wake(&self) {
        self.0.notify_one();
    }

    /// Runs forever. `next_in` gets the index of a stripe and returns when something is due there.
    /// `visit` does that at its time. `admit` waits before that while there is too much to do.
    pub async fn run<A: Future<Output = ()>>(
        &self,
        next_in: impl Fn(usize) -> Option<Instant>,
        visit: impl Fn(usize, Instant),
        admit: impl Fn() -> A,
    ) {
        loop {
            let mut next: Option<Instant> = None;
            for index in 0..Stripes::<()>::COUNT {
                let mut due = next_in(index);
                // Each pause for others costs a call into the system, so only work is worth one.
                if due.is_some_and(|due| due <= Instant::now()) {
                    admit().await;
                    visit(index, Instant::now());
                    yield_now().await;
                    due = next_in(index);
                }
                next = next.into_iter().chain(due).min();
            }
            sleep(PAUSE).await;
            match next {
                Some(next) => {
                    let _ = timeout_at(next, self.0.notified()).await;
                }
                None => self.0.notified().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        future::ready,
    };

    use tokio::{select, time::sleep_until};

    use super::*;

    /// How late a chore can be: the pause, and what the timers of Tokio add.
    const PATIENCE: Duration = Duration::from_millis(55);

    /// Chores that are numbers.
    #[derive(Default)]
    struct Table {
        stripes: Stripes<Agenda<u32>>,
        clock: Clock,
        done: RefCell<Vec<(u32, Instant)>>,
        visits: Cell<usize>,
    }

    impl Table {
        fn add(&self, index: usize, due: Instant, chore: u32) {
            self.stripes.at(index).add(due, chore);
            self.clock.wake();
        }

        async fn run<A: Future<Output = ()>>(&self, admit: impl Fn() -> A) {
            let next_in = |index| self.stripes.at(index).next();
            let visit = |index, now| {
                self.visits.update(|visits| visits + 1);
                let mut agenda = self.stripes.at(index);
                while let Some(chore) = agenda.take_due(now) {
                    self.done.borrow_mut().push((chore, now));
                }
            };
            self.clock.run(next_in, visit, admit).await;
        }

        /// Checks that exactly this chore was done since the last time, soon after it was due.
        fn assert_done(&self, chore: u32, due: Instant) {
            let done = self.done.take();
            assert_eq!(done.len(), 1, "{done:?}");
            assert_eq!(done[0].0, chore);
            assert!((due..=due + PATIENCE).contains(&done[0].1), "{done:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn visits_only_stripes_with_something_due() {
        let table = Table::default();
        let start = Instant::now();
        let work = async {
            sleep(Duration::from_secs(1)).await;
            assert_eq!(table.visits.get(), 0);
            for index in 0..Stripes::<()>::COUNT {
                let due = start + Duration::from_secs(2 + index as u64);
                table.add(index, due, index as u32);
            }
            // Those who say it too often cause no visits.
            for _ in 0..100 {
                table.clock.wake();
                sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(table.visits.get(), 0);
            for number in 0..Stripes::<()>::COUNT as u32 {
                let due = start + Duration::from_secs(2 + u64::from(number));
                sleep_until(due + PATIENCE).await;
                table.assert_done(number, due);
            }
            assert_eq!(table.visits.get(), Stripes::<()>::COUNT);
        };
        select! {
            () = table.run(|| ready(())) => {}
            () = work => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_due_earlier_than_the_rest_is_not_late() {
        let table = Table::default();
        let work = async {
            let last = Instant::now() + Duration::from_secs(100);
            // The visit for the last number leaves it in the stripe, and nobody wakes the clock then.
            table.add(199 % 5, last, 0);
            // At any time of the pause and of the sleep after it.
            for number in 1..200 {
                sleep(Duration::from_millis(u64::from(number) % 70)).await;
                let due = Instant::now() + Duration::from_millis(u64::from(number) % 3 * 60);
                table.add(number as usize % 5, due, number);
                sleep_until(due + PATIENCE).await;
                table.assert_done(number, due);
            }
            sleep_until(last + PATIENCE).await;
            table.assert_done(0, last);
        };
        select! {
            () = table.run(|| ready(())) => {}
            () = work => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn what_comes_during_a_sweep_is_not_forgotten() {
        let table = Table::default();
        let now = Instant::now();
        table.add(100, now, 0);
        let added = Cell::new(0);
        // Both the stripes before this one and those after it can get something meanwhile.
        let admit = || {
            if added.replace(added.get() + 1) == 0 {
                table.add(3, now, 1);
                table.add(100, now, 2);
                table.add(200, now, 3);
            }
            ready(())
        };
        select! {
            () = table.run(admit) => {}
            () = sleep(PATIENCE) => {}
        }
        let done: Vec<_> = table.done.take().iter().map(|(chore, _)| *chore).collect();
        assert_eq!(done, [0, 2, 3, 1]);
    }
}
