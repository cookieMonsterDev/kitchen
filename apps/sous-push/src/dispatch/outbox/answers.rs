//! What the answers of a provider mean for the deliveries and for their target.

use std::time::Duration;

use tokio::time::Instant;

use super::{Outbox, TargetWork};
use crate::{
    dispatch::{
        budget::LANES,
        clock::Time,
        delivery::{Delivery, after},
        pause::{PauseLength, REFUSED},
        tracker::{Gone, GoneActivity, Note, What},
    },
    message::{Activity, ActivityEvent},
    model::{Millis, ProviderKind},
    providers::{AnswerCounts, Outcome, Scope},
    rate::vary,
    reason::Reason,
    store::{GoneActivityToken, GoneDevice},
    story::Words,
};

/// How often a connection may give back a delivery that it did not send, before it waits.
const MAX_RETURNS: u32 = 3;
const RETURNS_WAIT: Duration = Duration::from_secs(10);

/// After this many answers in a row that refuse the credentials, a push service is paused. Fewer can
/// be the fault of single devices.
const MAX_REFUSALS: u32 = 20;

/// The devices of a target whose waits are known. For others, a request finds it out again.
const MAX_DEVICE_WAITS: usize = 10_000;

/// What one turn of a connection brought, before the outbox is locked for it.
#[derive(Default)]
pub(super) struct Turn {
    pub(super) notes: Vec<Note>,
    /// The deliveries that ended, by lane.
    pub(super) ended: [usize; LANES],
    /// Those that need the outbox.
    pub(super) others: Vec<(Delivery, Outcome)>,
    /// Those that were not sent, because the access token ended just before.
    pub(super) returned: Vec<Delivery>,
    pub(super) answers: AnswerCounts,
    pub(super) requests: u32,
    /// The start of the last request whose answer shows that the provider works.
    pub(super) works: Option<Instant>,
    pub(super) troubles: Vec<(Reason, Instant)>,
    pub(super) has_accepted: bool,
    /// Answers since the last accepted one that refuse the credentials.
    pub(super) refusals: u32,
    /// Probe generations that returned in this turn.
    pub(super) ended_probes: Vec<u64>,
}

impl Turn {
    /// Counts what a request says about the target.
    pub(super) fn count(&mut self, delivery: &Delivery, outcome: &Outcome, has_answer: bool) {
        let Some(sent_at) = delivery.sent_at else {
            return;
        };
        self.requests += 1;
        if has_answer {
            let counts = &mut self.answers;
            *match outcome {
                Outcome::Accepted { .. } => &mut counts.accepted,
                Outcome::DeviceGone { .. } if delivery.activity_token.is_none() => &mut counts.gone,
                Outcome::Failed {
                    counts_as_invalid: true,
                    ..
                } => &mut counts.invalid,
                _ => &mut counts.others,
            } += 1;
        }
        match outcome {
            Outcome::Accepted { .. } => {
                self.has_accepted = true;
                self.refusals = 0;
            }
            Outcome::Failed {
                reason: Reason::CredentialsRefused,
                ..
            } => {
                self.refusals += 1;
                return;
            }
            Outcome::Later { reason, .. } if is_trouble(*reason) => {
                self.troubles.push((*reason, sent_at.instant));
                return;
            }
            Outcome::Later {
                scope: Scope::Target,
                ..
            }
            | Outcome::Refused { .. }
            | Outcome::Again { .. } => return,
            _ => {}
        }
        self.works = self.works.max(Some(sent_at.instant));
    }
}

/// Whether many of these mean that the provider does not work.
fn is_trouble(reason: Reason) -> bool {
    matches!(
        reason,
        Reason::ProviderUnavailable | Reason::ProviderUnreachable | Reason::NoAnswer
    )
}

/// For the metrics.
pub(super) fn name_of(outcome: &Outcome, has_answer: bool) -> &'static str {
    match outcome {
        _ if !has_answer => "no_answer",
        Outcome::Accepted { .. } => "accepted",
        Outcome::Again { .. } | Outcome::Later { .. } => "later",
        Outcome::DeviceGone { .. } => "gone",
        Outcome::Failed { .. } => "failed",
        Outcome::Refused { .. } => "refused",
    }
}

impl TargetWork {
    /// Goes on with a delivery that was not accepted and did not fail.
    pub(super) fn go_on(
        &self,
        outbox: &mut Outbox,
        mut delivery: Delivery,
        outcome: Outcome,
        now: Time,
        notes: &mut Vec<Note>,
    ) {
        let hub = &*self.hub;
        let sent_at = delivery.sent_at.unwrap_or(now);
        match outcome {
            Outcome::Again { reason } if hub.is_stopping() => {
                if delivery.sent_at.is_none() {
                    delivery.history.explain_delay(now, || reason);
                }
                delivery.give_back(now, hub, notes);
            }
            Outcome::Again { reason } => {
                delivery.returns += 1;
                if delivery.returns > MAX_RETURNS {
                    let until = after(now, vary(RETURNS_WAIT));
                    let reason = Reason::ProviderUnavailable;
                    return delivery.store_wait(until, reason, None, now, hub, notes);
                }
                delivery.tell_return(now, reason);
                outbox.send_first(delivery);
            }
            Outcome::Later {
                reason: Reason::DeviceOffline,
                answer,
                ..
            } => {
                let ends_at = delivery.facts().ends_at();
                let until = crate::socket::protocol::offline_due_at(ends_at, now.millis);
                if until >= ends_at {
                    // Record why the delivery expired if not already captured by an earlier wait.
                    let already_offline =
                        delivery
                            .history
                            .story
                            .entries()
                            .last()
                            .is_some_and(|entry| {
                                entry.reason
                                    == Some(crate::reason::StoredReason::from(
                                        Reason::DeviceOffline,
                                    ))
                            });
                    if !already_offline {
                        delivery.tell_wait(now, Reason::DeviceOffline, None, answer.clone());
                    }
                }
                // Always store in `waiting` (never memory) so reconnecting devices and other
                // PostgreSQL nodes can immediately claim it.
                delivery.store_wait(until, Reason::DeviceOffline, answer, now, hub, notes);
            }
            Outcome::Later {
                wait,
                reason,
                scope,
                answer,
            } => {
                let tries = delivery.history.tries + 1;
                let until = match scope {
                    Scope::Delivery | Scope::Device => after(now, wait.after(tries)),
                    Scope::Target => {
                        hub.metrics.throttled(&self.key, reason);
                        let limit = Duration::MAX;
                        let length = PauseLength { wait, limit };
                        outbox.health.begin(reason, length, sent_at.instant, now)
                    }
                };
                // Apple refuses frequent silent updates for a device, but still takes notifications for it.
                let is_silent = delivery.tracked.message.content.is_silent();
                if scope == Scope::Device
                    && !is_silent
                    && outbox.device_waits.len() < MAX_DEVICE_WAITS
                {
                    let device = &delivery.device;
                    let name = (device.user.clone(), device.id.clone());
                    outbox.device_waits.insert(name, (until, reason));
                }
                let delivery = delivery.wait(until, reason, answer, now, hub, notes);
                outbox.extend(delivery, now);
            }
            Outcome::Refused {
                reason,
                answer,
                needs_new_token,
            } => {
                let until = outbox.health.begin(reason, REFUSED, sent_at.instant, now);
                outbox.add_problem(reason);
                if needs_new_token {
                    hub.providers.access().refresh(&self.key, sent_at.millis);
                }
                self.handle.get().inspect(|handle| handle.reopen());
                let delivery = delivery.wait(until, reason, Some(answer), now, hub, notes);
                outbox.extend(delivery, now);
            }
            Outcome::DeviceGone {
                valid_until,
                answer,
            } => {
                if let Some(activity) = delivery
                    .tracked
                    .message
                    .content
                    .extras
                    .as_deref()
                    .and_then(|extras| extras.activity.as_ref())
                    .cloned()
                {
                    if let Some(token) = delivery.activity_token.clone() {
                        notes.push(gone_activity(delivery, &activity, token, answer, now));
                    } else {
                        delivery.fail(Reason::ActivityUnknown, Some(answer), now, notes);
                    }
                } else {
                    notes.push(gone(delivery, valid_until, answer, now));
                }
            }
            Outcome::Accepted { provider_id } => delivery.accept(provider_id, now, notes),
            Outcome::Failed { reason, answer, .. } => delivery.fail(reason, answer, now, notes),
        }
    }

    /// Learns from the answers of a turn how the target is.
    pub(super) fn learn(&self, outbox: &mut Outbox, turn: &Turn, now: Time) {
        let health = &mut outbox.health;
        for &generation in &turn.ended_probes {
            health.end_probe(generation);
        }
        health.answered(turn.requests, turn.works, now.instant);
        for (reason, sent_at) in &turn.troubles {
            health.failed(*reason, *sent_at, now);
        }
        let mut answers = turn.answers;
        if self.is_stranger {
            // Whoever registers a device names a stranger. What it refuses tells nothing about the app.
            answers.others += answers.invalid + answers.gone;
            (answers.invalid, answers.gone) = (0, 0);
        }
        outbox.news.answers.add(&answers);
        if turn.has_accepted {
            outbox.refusals = 0;
        }
        outbox.refusals += turn.refusals;
        if turn.refusals == 0 || self.is_stranger {
            return;
        }
        let reason = Reason::CredentialsRefused;
        if self.key.provider == ProviderKind::WebPush {
            let is_paused = outbox.health.problem() == Some(reason);
            if !is_paused && outbox.refusals < MAX_REFUSALS {
                return;
            }
            outbox.refusals = 0;
            outbox.health.begin(reason, REFUSED, now.instant, now);
        }
        outbox.add_problem(reason);
    }
}

/// A device whose address does not exist any more.
fn gone(delivery: Delivery, valid_until: Option<Millis>, answer: Words, now: Time) -> Note {
    let app = &delivery.tracked.message.app;
    let device = &delivery.device;
    let address = device.address.as_ref().expect("the request went there");
    let sent_at = delivery.sent_at.unwrap_or(now);
    let device = GoneDevice {
        app: app.clone(),
        user: device.user.clone(),
        device: device.id.clone(),
        address_hash: address.hash(app),
        not_after: valid_until.unwrap_or(sent_at.millis),
    };
    Note {
        node: delivery.tracked.node,
        portion: None,
        what: What::Gone(Box::new(Gone {
            delivery,
            device,
            answer,
            at: now,
        })),
    }
}

/// A Live Activity token that APNs reported as `410`. Deletes only its row in `activities` and
/// never touches the device in `devices`.
fn gone_activity(
    delivery: Delivery,
    activity: &Activity,
    token: Box<str>,
    answer: Words,
    now: Time,
) -> Note {
    let app = delivery.tracked.message.app.clone();
    let user = delivery.device.user.clone();
    let device = delivery.device.id.clone();
    let kind = delivery
        .activity_kind
        .clone()
        .unwrap_or_else(|| activity.kind.clone());
    let name: Box<str> = match activity.event {
        ActivityEvent::Start => "".into(),
        ActivityEvent::Update | ActivityEvent::End => activity.name.clone(),
    };
    let gone = GoneActivityToken {
        app,
        user,
        device,
        kind,
        name,
        token,
    };
    Note {
        node: delivery.tracked.node,
        portion: None,
        what: What::GoneActivity(Box::new(GoneActivity {
            delivery,
            token: gone,
            answer,
            at: now,
        })),
    }
}
