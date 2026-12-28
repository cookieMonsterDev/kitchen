use std::{
    mem,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use tokio::time::Instant;

/// Lets something be logged only once in a while. A host that is down fails for every request.
#[derive(Debug)]
pub struct Throttle {
    interval: Duration,
    state: Mutex<ThrottleState>,
}

#[derive(Debug, Default)]
struct ThrottleState {
    passed_at: Option<Instant>,
    held_back: u64,
}

impl Throttle {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            state: Mutex::default(),
        }
    }

    /// Returns how many calls were held back since the last one that passed, or `None` when this
    /// one is held back too.
    pub fn pass(&self) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let is_recent = |time: Instant| time.elapsed() < self.interval;
        if state.passed_at.is_some_and(is_recent) {
            state.held_back += 1;
            return None;
        }
        state.passed_at = Some(Instant::now());
        Some(mem::take(&mut state.held_back))
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn passes_once_per_interval_and_counts_the_rest() {
        let interval = Duration::from_secs(10);
        let throttle = Throttle::new(interval);
        assert_eq!(throttle.pass(), Some(0));
        assert_eq!(throttle.pass(), None);
        advance(interval - Duration::from_millis(1)).await;
        assert_eq!(throttle.pass(), None);
        advance(Duration::from_millis(1)).await;
        assert_eq!(throttle.pass(), Some(2));
        assert_eq!(throttle.pass(), None);
        advance(interval).await;
        assert_eq!(throttle.pass(), Some(1));
    }
}
