//! The right of this node to work on its rows, for a limited time.

use std::{
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, SystemTime},
};

use futures_util::FutureExt;
use tokio::{
    sync::watch,
    time::{Instant, sleep},
};
use tokio_util::sync::CancellationToken;

use super::StoreError;
use crate::{
    model::{Millis, NodeId},
    outage::OutageLog,
    rate::vary,
};

/// Waits before a call to the database is repeated.
const FIRST_WAIT: Duration = Duration::from_millis(50);
const MAX_WAIT: Duration = Duration::from_secs(2);

/// The lease of this node, as all its parts see it. It is one row, and everything that the node works
/// on names it.
#[derive(Clone)]
pub struct Lease {
    duration: Duration,
    state: Arc<watch::Sender<State>>,
}

#[derive(Clone, Copy)]
struct State {
    node: NodeId,
    renewed: Moment,
    nodes: u32,
    /// How much later it is on the server of the database.
    clock_difference: Millis,
}

/// A time on both clocks. The first one stands still while a virtual machine is suspended, and the
/// second one can jump.
#[derive(Clone, Copy)]
pub struct Moment(Instant, SystemTime);

impl Moment {
    pub fn now() -> Self {
        Self(Instant::now(), SystemTime::now())
    }

    /// The longer one of what both clocks say.
    fn elapsed(self) -> Duration {
        let wall = self.1.elapsed().unwrap_or_default();
        self.0.elapsed().max(wall)
    }
}

impl Lease {
    /// `asked` is the time before the row was written.
    pub fn new(node: NodeId, duration: Duration, asked: Moment) -> Self {
        let state = State {
            node,
            renewed: asked,
            nodes: 1,
            clock_difference: 0,
        };
        Self {
            duration,
            state: Arc::new(watch::Sender::new(state)),
        }
    }

    /// The number that the rows of this node have as their lease.
    pub fn node(&self) -> NodeId {
        self.state.borrow().node
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// Whether a new request to a provider may start. Its answer still has to be recorded.
    pub fn allows_tries(&self) -> bool {
        self.age() < self.duration * 2 / 3
    }

    /// Whether the rows still belong to this node. When not, another one may have them already.
    pub fn is_held(&self) -> bool {
        self.age() < self.duration
    }

    /// The nodes that share the limits of providers, with this one.
    pub fn nodes(&self) -> u32 {
        self.state.borrow().nodes
    }

    /// Resolves when the node lost its lease and has another number. Everything that it held under
    /// `node` must be dropped.
    pub async fn lost(&self, node: NodeId) {
        let mut state = self.state.subscribe();
        // The sender is in `self`, so it cannot be gone.
        let _ = state.wait_for(|state| state.node != node).await;
    }

    /// Repeats a call to the database until it succeeds, with longer and longer waits. `call` gets
    /// whether what it writes may be stored already. The result is `None` after `give_up`, or when
    /// `node` lost its lease. An error means that no repeat could help.
    pub async fn insist<T, F>(
        &self,
        node: NodeId,
        give_up: &CancellationToken,
        outages: &OutageLog,
        call: impl Fn(bool) -> F,
    ) -> Result<Option<T>, StoreError>
    where
        F: Future<Output = Result<T, StoreError>>,
    {
        let mut is_repeated = false;
        let mut wait = FIRST_WAIT;
        while self.node() == node {
            let answer = AssertUnwindSafe(async { call(is_repeated).await }).catch_unwind();
            let error = match answer.await.unwrap_or(Err(StoreError::Panicked)) {
                Ok(output) => return Ok(Some(output)),
                Err(error) if error.is_closed() || error.is_hopeless() => return Err(error),
                Err(error) => error,
            };
            is_repeated |= matches!(error, StoreError::Unconfirmed(_));
            outages.record_failure(&error);
            tokio::select! {
                biased;
                () = give_up.cancelled() => break,
                () = self.lost(node) => break,
                () = sleep(vary(wait)) => {}
            }
            wait = MAX_WAIT.min(wait * 2);
        }
        Ok(None)
    }

    pub(super) fn renewed(&self, asked: Moment, nodes: u32) {
        self.state.send_modify(|state| {
            state.renewed = asked;
            state.nodes = nodes.max(1);
        });
    }

    /// Begins again with another number, because the rows of the old one are lost.
    pub(super) fn replaced(&self, node: NodeId, asked: Moment) {
        self.state.send_modify(|state| {
            state.node = node;
            state.renewed = asked;
        });
    }

    pub(super) fn clock_difference(&self) -> Millis {
        self.state.borrow().clock_difference
    }

    pub(super) fn set_clock_difference(&self, difference: Millis) {
        self.state
            .send_modify(|state| state.clock_difference = difference);
    }

    fn age(&self) -> Duration {
        let renewed = self.state.borrow().renewed;
        renewed.elapsed()
    }
}

#[cfg(test)]
impl Moment {
    pub fn long_ago() -> Self {
        Self(Instant::now(), SystemTime::UNIX_EPOCH)
    }
}

#[cfg(test)]
impl Lease {
    /// One for a store in memory.
    pub fn for_tests(duration: Duration) -> Self {
        Self::new(1, duration, Moment::now())
    }

    pub fn lose(&self) {
        self.replaced(self.node() + 1, Moment::now());
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;

    const DURATION: Duration = Duration::from_secs(30);

    #[tokio::test(start_paused = true)]
    async fn begins_no_try_when_the_lease_ends_soon() {
        let lease = Lease::for_tests(DURATION);
        advance(Duration::from_secs(19)).await;
        assert!(lease.allows_tries() && lease.is_held());
        advance(Duration::from_secs(1)).await;
        assert!(!lease.allows_tries() && lease.is_held());
        advance(Duration::from_secs(10)).await;
        assert!(!lease.is_held());
        lease.renewed(Moment::now(), 3);
        assert!(lease.allows_tries());
        assert_eq!(lease.nodes(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn counts_the_time_while_the_machine_was_suspended() {
        let slept = SystemTime::now() - DURATION;
        let lease = Lease::new(1, DURATION, Moment(Instant::now(), slept));
        assert!(!lease.is_held());
        let set_back = SystemTime::now() + DURATION;
        let lease = Lease::new(1, DURATION, Moment(Instant::now(), set_back));
        assert!(lease.allows_tries());
    }

    #[tokio::test(start_paused = true)]
    async fn tells_when_it_is_lost() {
        let lease = Lease::for_tests(DURATION);
        let node = lease.node();
        let waits = tokio::time::timeout(Duration::from_secs(1), lease.lost(node));
        assert!(waits.await.is_err());
        lease.lose();
        lease.lost(node).await;
        assert_ne!(lease.node(), node);
    }
}
