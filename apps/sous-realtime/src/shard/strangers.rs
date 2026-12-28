//! The HTTP connections of strangers: those that have not shown yet what they are for.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    time::Duration,
};

use futures_util::future::AbortHandle;
use tokio::{
    sync::Notify,
    time::{Instant, timeout},
};

/// Strangers that a shard keeps. New clients and the backend need only a moment to stop being one.
const LIMIT: usize = 1024;

/// How long a stranger may stay when others need its place. When many clients come back at once,
/// most strangers are clients whose turn has not come yet.
const GRACE: Duration = Duration::from_millis(100);

#[derive(Default)]
pub struct Strangers {
    /// From the oldest to the newest.
    connections: RefCell<BTreeMap<u64, Stranger>>,
    last_number: Cell<u64>,
    one_less: Notify,
}

struct Stranger {
    since: Instant,
    /// Ends the task that serves it.
    task: AbortHandle,
}

impl Strangers {
    /// Adds the newest one, and returns its number.
    pub fn add(&self, task: AbortHandle) -> u64 {
        let number = self.last_number.get() + 1;
        self.last_number.set(number);
        let since = Instant::now();
        let stranger = Stranger { since, task };
        self.connections.borrow_mut().insert(number, stranger);
        number
    }

    pub fn remove(&self, number: u64) {
        if self.connections.borrow_mut().remove(&number).is_some() {
            self.one_less.notify_one();
        }
    }

    /// Waits until there is room for one more. The one that did nothing useful for longest is
    /// dropped for that, as soon as its time is over.
    pub async fn make_room(&self) {
        while let Some(time_left) = self.time_left() {
            let one_less = self.one_less.notified();
            if timeout(time_left, one_less).await.is_err()
                && let Some((_, oldest)) = self.connections.borrow_mut().pop_first()
            {
                oldest.task.abort();
            }
        }
    }

    /// How long the oldest one may still stay, if there is no room.
    fn time_left(&self) -> Option<Duration> {
        let connections = self.connections.borrow();
        let (_, oldest) = connections.first_key_value()?;
        (connections.len() >= LIMIT).then(|| GRACE.saturating_sub(oldest.since.elapsed()))
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{FutureExt, future::Abortable, poll};
    use std::future::pending;
    use tokio::time::advance;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_oldest_makes_room_when_its_time_is_over() {
        let strangers = Strangers::default();
        let (tasks, numbers): (Vec<_>, Vec<_>) = (0..LIMIT)
            .map(|_| {
                assert!(strangers.make_room().now_or_never().is_some());
                let (task, registration) = AbortHandle::new_pair();
                let number = strangers.add(task);
                (Abortable::new(pending::<()>(), registration), number)
            })
            .unzip();
        let mut tasks = tasks.into_iter();
        let mut is_dropped = || tasks.next().unwrap().now_or_never().is_some();

        // Somebody else shows what it is for.
        let mut room = Box::pin(strangers.make_room());
        assert!(poll!(&mut room).is_pending());
        strangers.remove(numbers[1]);
        assert!(poll!(&mut room).is_ready());

        strangers.add(AbortHandle::new_pair().0);
        let mut room = Box::pin(strangers.make_room());
        advance(GRACE / 2).await;
        assert!(poll!(&mut room).is_pending());
        advance(GRACE).await;
        assert!(poll!(&mut room).is_ready());
        assert!(is_dropped());
        assert!(!is_dropped());
        assert!(!is_dropped());
    }
}
