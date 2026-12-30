//! What a preview asks about a target, without changing it for others.

use tokio::time::Instant;

use super::{
    CHUNK, SLOW_WAIT, TargetWork, before_end, level, meter_of, most, share_of, slow_until,
};
use crate::{
    decision::{MessageFacts, TargetState},
    dispatch::{Hub, clock::Time, delivery::SILENT_DELAY},
    message::Device,
    model::{Lane, Millis},
    providers::Provider,
    rate::Meter,
    reason::Reason,
    transport::Target,
};

/// What a preview keeps to itself about a target: its own devices, which no outbox has.
pub struct Rehearsal {
    is_stranger: bool,
    /// See [`most`].
    most: usize,
    /// For a target that is not in use.
    limit: Option<Meter>,
    /// Those that would go out before the next one.
    count: usize,
    pub(super) backlog_until: Option<Instant>,
    /// Whether one may wait, or wait for another time than shown.
    pub(super) is_uncertain: bool,
}

impl Rehearsal {
    pub fn new(target: &Target, provider: &dyn Provider, hub: &Hub) -> Self {
        let (is_stranger, limit) = (target.is_stranger(), meter_of(provider, hub));
        Self {
            is_stranger,
            most: most(is_stranger, limit.as_ref()),
            limit,
            count: 0,
            backlog_until: None,
            is_uncertain: false,
        }
    }

    pub fn is_uncertain(&self) -> bool {
        self.is_uncertain
    }

    /// The state for the next device. `open` is the target when it is in use.
    pub fn state_for(
        &mut self,
        open: Option<&TargetWork>,
        device: &Device,
        facts: &MessageFacts,
        now: Time,
        hub: &Hub,
    ) -> TargetState {
        let mut state = match open {
            Some(target) => target.state_for(device, facts, now, Some(self)),
            None if self.fills(hub, facts.lane, 0) => {
                let backlog_until = self.backlog_until.get_or_insert(now.instant);
                let until = slow_until(backlog_until, 0, None, SLOW_WAIT, now);
                let until = before_end(until, facts);
                TargetState {
                    paused: Some((until, Reason::ProviderBusy)),
                }
            }
            None => TargetState::default(),
        };
        if state == TargetState::default() {
            state.paused = self.wait_in_line(open, facts.lane, now);
            self.count += 1;
        }
        state
    }

    /// Looks at those in front of the next one. Only the limit of the configuration tells how long they
    /// take.
    fn wait_in_line(
        &mut self,
        open: Option<&TargetWork>,
        lane: Lane,
        now: Time,
    ) -> Option<(Millis, Reason)> {
        let (limit, urgent, others) = match open {
            Some(target) => {
                let (urgent, others) = target.ready_before(lane, now.instant);
                (&target.limit, urgent, others)
            }
            None => (&self.limit, 0, 0),
        };
        self.is_uncertain |= urgent + others > 0;
        let (limit, count) = (limit.as_ref()?, others + self.count);
        let until = limit.allowed_after(urgent, count, share_of(lane), now.instant);
        let until = now.millis_at(until);
        let has_to_wait = until - now.millis > SILENT_DELAY;
        self.is_uncertain |= has_to_wait;
        has_to_wait.then_some((until, Reason::SpeedLimit))
    }

    /// Whether the next one has to wait because of those before it. `before` are those that the target
    /// already has.
    pub(super) fn fills(&mut self, hub: &Hub, lane: Lane, before: usize) -> bool {
        // They get there in chunks.
        let count = self.count - self.count % self.most.min(CHUNK);
        let is_full = count > 0 && before + count >= level(hub, self.most, lane, before + count);
        self.is_uncertain |= is_full;
        is_full && self.is_stranger
    }
}
