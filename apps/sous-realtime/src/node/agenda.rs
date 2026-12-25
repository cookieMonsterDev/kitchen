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
    pub fn add(&mut self, due: Instant, event: T) {
        self.0.insert((due, event));
    }

    pub fn remove(&mut self, due: Instant, event: T) {
        self.0.remove(&(due, event));
    }

    pub fn take_due(&mut self, now: Instant) -> Option<T> {
        if self.next()? > now {
            return None;
        }
        self.0.pop_first().map(|(_, event)| event)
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

    /// Runs forever. `visit` gets the index of a stripe, does what is due there, and returns when
    /// it wants to be called again. `admit` waits before that while there is too much to do.
    pub async fn run<A: Future<Output = ()>>(
        &self,
        mut visit: impl FnMut(usize, Instant) -> Option<Instant>,
        admit: impl Fn() -> A,
    ) {
        loop {
            let mut next: Option<Instant> = None;
            for index in 0..Stripes::<()>::COUNT {
                admit().await;
                let due = visit(index, Instant::now());
                next = next.into_iter().chain(due).min();
                yield_now().await;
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
