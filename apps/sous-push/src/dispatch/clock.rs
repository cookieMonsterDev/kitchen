//! One time on two clocks: that of the process for waiting, and that of the system for the database.

use tokio::time::Instant;

use crate::model::Millis;

#[derive(Clone, Copy, Debug)]
pub struct Time {
    pub instant: Instant,
    pub millis: Millis,
}

impl Time {
    pub fn now() -> Self {
        let instant = Instant::now();
        Self {
            instant,
            millis: system_time(instant),
        }
    }

    /// When the clock of the process shows this, seen from this time.
    pub fn millis_at(self, instant: Instant) -> Millis {
        let ahead = crate::model::millis(instant.saturating_duration_since(self.instant));
        self.millis.saturating_add(ahead)
    }
}

#[cfg(not(test))]
fn system_time(_: Instant) -> Millis {
    crate::model::now()
}

/// Follows the clock of tokio, which tests pause and move.
#[cfg(test)]
fn system_time(instant: Instant) -> Millis {
    use std::{sync::LazyLock, time::Duration};

    use crate::model::{millis, now};

    // Before the start of each clock. A time before it would be rounded in the other direction.
    static START: LazyLock<(std::time::Instant, Millis)> = LazyLock::new(|| {
        let earlier = Duration::from_secs(1);
        (std::time::Instant::now() - earlier, now() - millis(earlier))
    });
    let (start, millis_at_start) = *START;
    millis_at_start + millis(instant.into_std() - start)
}
