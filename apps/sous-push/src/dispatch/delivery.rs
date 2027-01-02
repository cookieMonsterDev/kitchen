//! One message on its way to one device.

use std::{sync::Arc, time::Duration};

use super::{
    Hub,
    clock::Time,
    tracker::{Note, Tracked},
};
use crate::{
    decision::{End, MessageFacts, Verdict, decide_message, decide_wait, is_from_provider},
    message::{Device, Ended, Message},
    model::{Lane, Millis, NodeId, ReplaceId, Status, millis},
    providers::Prepared,
    reason::{Reason, StoredReason},
    store::NewWait,
    story::{Entry, Step, Story, Words},
    webhooks::{DelayedEvent, Event},
};

/// A longer delay needs a reason in the story.
pub const SILENT_DELAY: Millis = 1_000;

/// A longer wait needs a row in the table.
pub const MAX_WAIT_IN_MEMORY: Millis = 2_000;

/// A longer wait for a provider is an event.
const DELAY_FOR_EVENT: Millis = 30_000;

pub struct Delivery {
    pub(super) tracked: Arc<Tracked>,
    pub(super) device: Device,
    pub(super) prepared: Arc<Prepared>,
    /// Pending clear-everywhere IDs for this user, or `None` when empty (zero allocation).
    pub(super) clears: Option<Arc<[ReplaceId]>>,
    /// Position of this recipient in `tracked.message.recipients` (for campaign tracking tokens).
    pub(super) position: u16,
    /// Live Activity push token for this device (APNs path and FCM `live_activity_token`).
    pub(super) activity_token: Option<Box<str>>,
    /// Live Activity `kind` from the matched `activities` row (used to delete only that row on 410).
    pub(super) activity_kind: Option<Box<str>>,
    pub(super) history: History,
    /// When it came to the outbox.
    pub(super) queued_at: Time,
    /// When the request of this try went out.
    pub(super) sent_at: Option<Time>,
    /// How often a connection gave it back without a try.
    pub(super) returns: u32,
    /// Whether it goes to the address that replaced a gone one. That happens only once.
    pub(super) has_new_address: bool,
    /// Whether its request could not be made, because there was no access token any more.
    pub(super) lacks_access: bool,
    /// Probe generation if this delivery was sent as the single post-pause probe.
    pub(super) probe: Option<u64>,
}

/// What happened to a delivery so far.
#[derive(Clone)]
pub struct History {
    pub tries: u32,
    pub story: Story,
    /// From when on a delay has no reason in the story yet.
    pub since: Millis,
    /// Why it was loaded late, if it was.
    pub loaded_late: Reason,
}

impl History {
    /// Tells why it waited until now, when that was long.
    pub fn explain_delay(&mut self, now: Time, reason: impl FnOnce() -> Reason) {
        if now.millis - self.since > SILENT_DELAY {
            self.story.push(Entry::waiting(self.since, reason(), None));
            self.since = now.millis;
        }
    }
}

/// The facts of a message for [`crate::decision`].
pub fn facts_of(message: &Message, is_app_known: bool) -> MessageFacts {
    MessageFacts {
        is_app_known,
        lane: message.lane,
        urgency: message.urgency,
        due_at: message.due_at(),
        expires_at: message.expires_at,
        was_tried: false,
        is_confirmation: message.is_confirmation(),
    }
}

#[cfg(test)]
pub(crate) fn facts_of_for_tests(message: &Message, is_app_known: bool) -> MessageFacts {
    facts_of(message, is_app_known)
}

impl Delivery {
    pub fn user(&self) -> &str {
        &self.device.user
    }

    pub fn device(&self) -> &str {
        &self.device.id
    }

    pub fn message_id(&self) -> crate::model::MessageId {
        self.tracked.message.id
    }

    pub(super) fn lane(&self) -> Lane {
        self.tracked.message.lane
    }

    /// The app was known when it was loaded.
    pub(super) fn facts(&self) -> MessageFacts {
        MessageFacts {
            was_tried: self.history.tries > 0 || self.sent_at.is_some(),
            ..facts_of(&self.tracked.message, true)
        }
    }

    /// Whether this node does not send it any more: another one has it, or its message ended.
    pub(super) fn is_over(&self, node: NodeId, now: Time) -> bool {
        self.tracked.node != node || decide_message(&self.facts(), now.millis) != Verdict::Send
    }

    /// The time since its request went out.
    pub(super) fn took(&self, now: Time) -> Option<Duration> {
        let sent_at = self.sent_at?;
        Some(now.instant.duration_since(sent_at.instant))
    }

    /// Tells why it waited until now, when that was long. `reason` is that of the outbox, but it can
    /// have waited longer for the loader.
    pub(super) fn explain_delay(&mut self, now: Time, reason: impl FnOnce() -> Reason) {
        let queued_at = self.queued_at.millis;
        let loaded_late = self.history.loaded_late;
        let was_queued_late = queued_at - self.history.since > now.millis - queued_at;
        self.history.explain_delay(now, || {
            if was_queued_late {
                loaded_late
            } else {
                reason()
            }
        });
    }

    /// Tells that it waits from now on, after the try whose answer it just got.
    pub(super) fn tell_wait(
        &mut self,
        now: Time,
        reason: Reason,
        until: Option<Millis>,
        answer: Option<Words>,
    ) {
        let History {
            tries,
            story,
            since,
            ..
        } = &mut self.history;
        if let Some(sent_at) = self.sent_at.take() {
            *tries += 1;
            story.push(Entry::tried(sent_at.millis, *tries));
        }
        let entry = Entry::waiting(now.millis, reason, until);
        story.push(entry.with_answer(answer));
        *since = until.unwrap_or(now.millis);
    }

    /// Tells why it goes out again at once. When nobody looked at its request, that is also the reason for
    /// the time since it went out.
    pub(super) fn tell_return(&mut self, now: Time, reason: Reason) {
        if self.sent_at.is_some() {
            return self.tell_wait(now, reason, None, None);
        }
        let History { story, since, .. } = &mut self.history;
        story.push(Entry::waiting(*since, reason, None));
        *since = now.millis;
    }

    pub(super) fn accept(self, provider_id: Option<Box<str>>, now: Time, notes: &mut Vec<Note>) {
        self.end(Status::Accepted, None, provider_id, None, now, notes);
    }

    pub(super) fn stop(
        self,
        end: End,
        reason: Reason,
        answer: Option<Words>,
        now: Time,
        notes: &mut Vec<Note>,
    ) {
        self.end(end.into(), Some(reason), None, answer, now, notes);
    }

    pub(super) fn fail(
        self,
        reason: Reason,
        answer: Option<Words>,
        now: Time,
        notes: &mut Vec<Note>,
    ) {
        self.stop(End::Failed, reason, answer, now, notes);
    }

    fn end(
        self,
        status: Status,
        reason: Option<Reason>,
        provider_id: Option<Box<str>>,
        answer: Option<Words>,
        now: Time,
        notes: &mut Vec<Note>,
    ) {
        let took = self.took(now);
        let ended = Ended {
            provider: self.device.provider(),
            status,
            reason,
            tries: self.history.tries + u32::from(took.is_some()),
            finished_at: now.millis,
            took: took.map(|took| took.as_millis().try_into().unwrap_or(u32::MAX)),
            provider_id,
            user: self.device.user,
            device: self.device.id,
            story: self.history.story,
        };
        let ended = match answer {
            Some(answer) => ended.answered(answer),
            None => ended,
        };
        self.tracked.end(ended, notes);
    }

    /// Returns it when it only waits for a moment, and stores it when it waits longer. When it would
    /// wait for too long, it ends. One with a replace key is always stored: when it comes back, the loader
    /// finds out whether there is a newer message meanwhile.
    pub(super) fn wait(
        mut self,
        until: Millis,
        reason: Reason,
        answer: Option<Words>,
        now: Time,
        hub: &Hub,
        notes: &mut Vec<Note>,
    ) -> Option<Self> {
        let has_key = self.tracked.message.replace_id.is_some();
        let is_short = until - now.millis <= MAX_WAIT_IN_MEMORY && !has_key && !hub.is_stopping();
        let verdict = decide_wait(&self.facts(), until, reason);
        if is_short && matches!(verdict, Verdict::Wait { .. }) {
            self.tell_wait(now, reason, Some(until), answer);
            return Some(self);
        }
        self.store_wait(until, reason, answer, now, hub, notes);
        None
    }

    /// Stores it until a time, or ends it when that is too late for its message.
    pub(super) fn store_wait(
        mut self,
        until: Millis,
        reason: Reason,
        answer: Option<Words>,
        now: Time,
        hub: &Hub,
        notes: &mut Vec<Note>,
    ) {
        if let Verdict::End { end, reason } = decide_wait(&self.facts(), until, reason) {
            return self.stop(end, reason, answer, now, notes);
        }
        let event = self.delayed_event(until, reason, now, hub);
        let provider = self.device.provider();
        self.tell_wait(now, reason, Some(until), answer);
        let wait = NewWait {
            message: Arc::clone(&self.tracked.message),
            user: self.device.user,
            device: self.device.id,
            provider,
            due_at: until,
            reason,
            tries: self.history.tries,
            story: self.history.story,
            was_waiting: self.tracked.was_waiting(),
        };
        self.tracked.store_wait(wait, event, notes);
    }

    /// The first time that a provider makes it wait for long. Campaign deliveries never emit
    /// `message.*` events.
    fn delayed_event(&self, until: Millis, reason: Reason, now: Time, hub: &Hub) -> Option<Event> {
        if self.tracked.message.campaign.is_some() || self.tracked.message.is_confirmation() {
            return None;
        }
        let is_long = |from, until| until - from > DELAY_FOR_EVENT;
        if !is_from_provider(reason) || !is_long(now.millis, until) {
            return None;
        }
        let mut entries = self.history.story.entries().iter();
        let was_told = entries.any(|entry| {
            let is_long = entry.until.is_some_and(|until| is_long(entry.at, until));
            let is_from_provider = matches!(entry.reason, Some(StoredReason::Known(reason))
                if is_from_provider(reason));
            entry.step == Step::Waiting && is_long && is_from_provider
        });
        if was_told {
            return None;
        }
        let message = &self.tracked.message;
        hub.events.message_delayed(&DelayedEvent {
            id: message.id,
            app: &message.app,
            lane: message.lane,
            user: &self.device.user,
            device: &self.device.id,
            reason,
            until,
            at: now.millis,
        })
    }

    /// It is not sent by this node, because it stops.
    pub(super) fn give_back(self, now: Time, hub: &Hub, notes: &mut Vec<Note>) {
        if self.history.story.is_empty() {
            return self.tracked.give_back();
        }
        // Without its row, nobody would know what happened to it.
        self.store_wait(now.millis, Reason::ServerRestarted, None, now, hub, notes);
    }
}

/// The end of a wait from now on.
pub fn after(now: Time, wait: Duration) -> Millis {
    now.millis.saturating_add(millis(wait))
}
