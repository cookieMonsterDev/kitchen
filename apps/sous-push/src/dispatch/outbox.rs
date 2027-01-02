//! The deliveries of one target that are ready, by lane. Its connections take them from there, and
//! bring back what the provider answered.

mod answers;
mod rehearsal;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    mem,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

use tokio::{
    sync::{Notify, watch},
    time::{Instant, sleep_until},
};

use super::{
    Hub, SWEEP_INTERVAL, TargetReport,
    budget::LANES,
    clock::Time,
    delivery::{Delivery, MAX_WAIT_IN_MEMORY, after},
    guard::guarded,
    pause::{Allowance, Health},
    tracker::Note,
};
use crate::{
    clears,
    decision::{MessageFacts, TargetState, Verdict, decide_message},
    locks,
    message::Device,
    model::{Lane, Millis},
    outage::OutageLog,
    providers::{
        AccessState, AnswerCounts, Outcome, Personal, Provider, TargetKey, outcome_of_error,
    },
    rate::{Meter, Share},
    reason::{Reason, Refusal},
    transport::{Answer, ConnectionState, PushRequest, SendError, Target, TargetHandle, Work},
};

use answers::{Turn, name_of};
pub use rehearsal::Rehearsal;

/// What a target can have of the memory for deliveries in each lane: half of what is free, so that
/// some is left for others whose provider is faster, but within these limits.
const MIN_LEVEL: usize = 64;
const MAX_LEVEL: usize = 4_096;

/// What a stranger can have. All of them together leave some for the others.
const STRANGER_LEVEL: usize = 16;

/// What a target can have whose configured limit is low: as much as may go out in this time. The others
/// wait in the table, where they can be seen, cancelled and replaced.
const LIMITED_TIME: Duration = Duration::from_secs(4);

const CHUNK: usize = 256;

/// A target is slow when it had all of that for this time, and needs longer than this for what it has.
/// Then more messages wait in the table.
const SLOW_AFTER: Duration = Duration::from_secs(1);
const SLOW_TIME: Duration = Duration::from_secs(2);

/// The shortest and the longest wait for a target that is slow, and the one for a target whose speed is
/// not known. The target can become faster meanwhile, and nobody makes the wait shorter then.
const MIN_SLOW_WAIT: Duration = Duration::from_secs(1);
const MAX_SLOW_WAIT: Duration = Duration::from_mins(1);
const SLOW_WAIT: Duration = Duration::from_secs(5);

/// The longest wait for the limit of rate, which does not change, and for an unknown push server. That has
/// so few at a time that all others would only come back to wait again.
const MAX_STEADY_WAIT: Duration = Duration::from_mins(5);

/// How long a target waits at a time for an access token that could not be made.
const ACCESS_WAIT: Duration = Duration::from_secs(30);

/// How soon a node whose lease ends soon looks whether it was renewed.
const LEASE_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// Problems of one target that wait for its alerts.
const MAX_PROBLEMS: usize = 100;

/// What the connections of a target work on. It has the outbox, the limit of rate, the pause and the
/// access token of the target.
pub struct TargetWork {
    key: TargetKey,
    provider: Arc<dyn Provider>,
    /// See [`Target::is_one_of_many`].
    is_one_of_many: bool,
    /// See [`Target::is_stranger`].
    is_stranger: bool,
    access: watch::Receiver<AccessState>,
    limit: Option<Meter>,
    /// See [`most`].
    most: AtomicUsize,
    handle: OnceLock<TargetHandle>,
    hub: Arc<Hub>,
    outbox: Mutex<Outbox>,
    /// Told one by one, for connections that take everything, and for those with room only for urgent
    /// ones.
    wake: Notify,
    wake_urgent: Notify,
    /// Whether a delivery may have to wait. Without that, nobody needs the lock to know it.
    has_trouble: AtomicBool,
    last_accepted: AtomicI64,
    outage: OutageLog,
}

/// The limit of the configuration.
fn meter_of(provider: &dyn Provider, hub: &Hub) -> Option<Meter> {
    let (count, per) = provider.limit()?;
    let meter = Meter::new(count, per, Duration::from_secs(1));
    meter.share_between(hub.lease.nodes());
    Some(meter)
}

/// What a lane can use of the limit.
fn share_of(lane: Lane) -> Share {
    match lane {
        Lane::Urgent => Share::All,
        Lane::Direct | Lane::Campaign => Share::NotUrgent,
    }
}

struct Outbox {
    lanes: [LaneState; LANES],
    /// How many came, so that those with the same end of a wait keep their order.
    arrivals: u64,
    health: Health,
    /// The problem that the log knows, and the pause that the metrics know.
    logged_problem: Option<Reason>,
    told_pause: Option<Reason>,
    /// The end of the pause that began because there was no access token.
    access_pause: Option<Instant>,
    /// The devices that have to wait, as the provider asked.
    device_waits: HashMap<(Box<str>, Box<str>), (Millis, Reason)>,
    /// The last time when the target could not take something, and why.
    held: Option<(Instant, Reason)>,
    /// Answers in a row that refuse the credentials.
    refusals: u32,
    news: TargetNews,
    is_closed: bool,
    last_used: Instant,
}

#[derive(Default)]
struct LaneState {
    queue: VecDeque<Delivery>,
    /// Those that wait for a moment, by the end of the wait.
    delayed: BTreeMap<(Instant, u64), Delivery>,
    /// Those in the queue, those that wait for a moment, and those with a connection.
    count: usize,
    /// Since when the target has all that it can have.
    full_since: Option<Instant>,
    /// When the limit of rate allows the next one.
    limited_until: Option<Instant>,
    /// When the last of those could go out that wait in the table because the target is slow.
    backlog_until: Option<Instant>,
}

/// What the alerts of a target need to know.
#[derive(Default)]
pub struct TargetNews {
    pub answers: AnswerCounts,
    /// The reasons of pauses, one for each case.
    pub problems: Vec<Reason>,
}

impl TargetNews {
    pub fn is_empty(&self) -> bool {
        self.answers == AnswerCounts::default() && self.problems.is_empty()
    }
}

impl LaneState {
    /// Those that no connection has.
    fn waiting(&self) -> usize {
        self.queue.len() + self.delayed.len()
    }

    /// Those that a connection could take now.
    fn ready(&self, now: Instant) -> usize {
        self.queue.len() + self.delayed.range(..=(now, u64::MAX)).count()
    }

    /// Queues those whose wait is over, behind those that could go before.
    fn end_delays(&mut self, now: Instant) {
        while let Some(entry) = self.delayed.first_entry()
            && entry.key().0 <= now
        {
            self.queue.push_back(entry.remove());
        }
    }

    /// When a connection can take the next one, as far as only this lane is asked.
    fn next_at(&self, now: Instant) -> Option<Instant> {
        let queued = (!self.queue.is_empty()).then(|| self.limited_until.unwrap_or(now));
        let delayed = self.delayed.keys().next().map(|(until, _)| *until);
        queued.into_iter().chain(delayed).min()
    }
}

/// When a connection may find something.
enum Next {
    Now,
    At(Instant),
    WithAccess,
    /// After something else happens.
    Unknown,
}

impl Outbox {
    fn new(is_stranger: bool, now: Instant) -> Self {
        Self {
            lanes: Default::default(),
            arrivals: 0,
            health: if is_stranger {
                Health::of_stranger(now)
            } else {
                Health::new(now)
            },
            logged_problem: None,
            told_pause: None,
            access_pause: None,
            device_waits: HashMap::new(),
            held: None,
            refusals: 0,
            news: TargetNews::default(),
            is_closed: false,
            last_used: now,
        }
    }

    fn lane(&mut self, lane: Lane) -> &mut LaneState {
        &mut self.lanes[lane as usize]
    }

    /// Those that no connection has.
    fn waiting(&self) -> usize {
        self.lanes.iter().map(LaneState::waiting).sum()
    }

    /// Why a delivery that came at this time is still here.
    fn reason_since(&self, queued_at: Instant) -> Reason {
        match self.held {
            Some((until, reason)) if until >= queued_at => reason,
            _ => Reason::ProviderBusy,
        }
    }

    /// Why those that are here need so long.
    fn reason_now(&self, now: Instant) -> Reason {
        let reason = self.health.problem();
        reason.unwrap_or_else(|| self.reason_since(now - SLOW_AFTER))
    }

    /// Why the target holds deliveries back. After a pause, that goes on while those that came find out
    /// whether the target works. When none comes, nothing is held back.
    fn holds_back(&self, now: Instant) -> Option<Reason> {
        let is_empty = self.lanes.iter().all(|lane| lane.count == 0);
        if is_empty && self.health.paused(now).is_none() {
            return None;
        }
        self.health.problem()
    }

    /// Adds deliveries. They go out when the wait in their story is over.
    fn extend(&mut self, deliveries: impl IntoIterator<Item = Delivery>, now: Time) {
        for delivery in deliveries {
            self.arrivals += 1;
            let number = self.arrivals;
            let lane = self.lane(delivery.lane());
            lane.count += 1;
            let wait = delivery.history.since - now.millis;
            if wait <= 0 {
                lane.end_delays(now.instant);
                lane.queue.push_back(delivery);
                continue;
            }
            let until = now.instant + Duration::from_millis(wait.unsigned_abs());
            lane.delayed.insert((until, number), delivery);
        }
    }

    /// Adds a delivery before all others.
    fn send_first(&mut self, delivery: Delivery) {
        let lane = self.lane(delivery.lane());
        lane.count += 1;
        lane.queue.push_front(delivery);
    }

    /// Removes everything that no connection has.
    fn drain(&mut self) -> Vec<Delivery> {
        let mut all = Vec::with_capacity(self.waiting());
        for lane in &mut self.lanes {
            lane.count -= lane.waiting();
            all.extend(mem::take(&mut lane.delayed).into_values());
            all.extend(lane.queue.drain(..));
        }
        all
    }

    /// Tells the alerts of the target about a pause.
    fn add_problem(&mut self, reason: Reason) {
        if self.news.problems.len() < MAX_PROBLEMS {
            self.news.problems.push(reason);
        }
    }
}

/// What a target can have in a lane, however much memory is free.
fn most(is_stranger: bool, limit: Option<&Meter>) -> usize {
    if is_stranger {
        return STRANGER_LEVEL;
    }
    limit.map_or(MAX_LEVEL, |limit| {
        let count = LIMITED_TIME.div_duration_f64(limit.each(Share::All)) as usize;
        count.clamp(1, MAX_LEVEL)
    })
}

/// What a target can have in a lane where it has `count`.
fn level(hub: &Hub, most: usize, lane: Lane, count: usize) -> usize {
    let least = most.min(MIN_LEVEL);
    // Without a look at the memory, when it does not matter.
    if count < least || least == most {
        return least;
    }
    hub.places.free(lane).count.clamp(least, most)
}

/// The end of the wait for a target that is slow, which has one more delivery then. It has `count` and
/// needs the time `each` for one.
fn slow_until(
    backlog_until: &mut Instant,
    count: usize,
    each: Option<Duration>,
    longest: Duration,
    now: Time,
) -> Millis {
    let count = count.try_into().unwrap_or(u32::MAX);
    let wait = each.map_or(SLOW_WAIT, |each| (each * count).max(MIN_SLOW_WAIT));
    let longest = now.instant + longest;
    let until = (*backlog_until).max(now.instant + wait).min(longest);
    // Those that would wait longer come back then. If they made others wait even longer, the target
    // would have nothing to do until then.
    *backlog_until = (until + each.unwrap_or_default()).min(longest);
    now.millis_at(until)
}

/// The end of a wait that is only an estimate. A message that would expire before gets one more chance.
fn before_end(until: Millis, facts: &MessageFacts) -> Millis {
    until.min(facts.ends_at() - 1_000)
}

impl TargetWork {
    pub(super) fn new(target: &Target, provider: Arc<dyn Provider>, hub: Arc<Hub>) -> Self {
        let key = target.key.clone();
        let (is_stranger, limit) = (target.is_stranger(), meter_of(&*provider, &hub));
        Self {
            is_one_of_many: target.is_one_of_many(),
            is_stranger,
            access: hub.providers.access().watch(&key),
            most: most(is_stranger, limit.as_ref()).into(),
            limit,
            handle: OnceLock::new(),
            outbox: Mutex::new(Outbox::new(target.is_stranger(), Instant::now())),
            wake: Notify::new(),
            wake_urgent: Notify::new(),
            has_trouble: AtomicBool::new(false),
            last_accepted: AtomicI64::new(Millis::MIN),
            // The origin of a push service would tell about the devices.
            outage: OutageLog::new(format!("{} of {}", key.provider.name(), key.app)),
            key,
            provider,
            hub,
        }
    }

    pub(super) fn key(&self) -> &TargetKey {
        &self.key
    }

    pub(super) fn is_one_of_many(&self) -> bool {
        self.is_one_of_many
    }

    pub(super) fn is_stranger(&self) -> bool {
        self.is_stranger
    }

    /// How many deliveries it should get at once.
    pub(super) fn chunk(&self) -> usize {
        self.most.load(Relaxed).min(CHUNK)
    }

    /// Whether this is all that it can have, however much memory is free. Then nobody needs to see
    /// first how fast it is.
    fn is_most(&self, count: usize) -> bool {
        let most = self.most.load(Relaxed);
        most < MAX_LEVEL && count >= most
    }

    /// The connections of the target, once they are there.
    pub(super) fn set_handle(&self, handle: TargetHandle) {
        let _ = self.handle.set(handle);
    }

    fn connections(&self) -> ConnectionState {
        self.handle
            .get()
            .map(TargetHandle::state)
            .unwrap_or_default()
    }

    pub(super) fn report(&self, now: Time) -> TargetReport {
        let outbox = self.lock();
        let pause = outbox.health.paused(now.instant);
        TargetReport {
            key: self.key.clone(),
            connections: self.connections(),
            queued: outbox.waiting(),
            paused: pause.map(|(until, reason)| (until.millis, reason)),
        }
    }

    /// Whether a delivery has to wait for the target now. When the target is slow, each one makes those
    /// after it wait longer. A preview keeps to itself what it would change.
    pub(super) fn state_for(
        &self,
        device: &Device,
        facts: &MessageFacts,
        now: Time,
        mut preview: Option<&mut Rehearsal>,
    ) -> TargetState {
        if preview.is_none() && !self.has_trouble.load(Relaxed) {
            return TargetState::default();
        }
        let mut outbox = self.lock();
        let pause = outbox.health.paused(now.instant);
        let pause = pause.map(|(until, reason)| (until.millis, reason));
        // Without a copy of the names when no device waits, which is the rule.
        let device_wait = if outbox.device_waits.is_empty() {
            None
        } else {
            let name = (device.user.clone(), device.id.clone());
            outbox.device_waits.get(&name).copied()
        };
        let asked = [pause, device_wait].into_iter().flatten();
        let paused = asked.max_by_key(|(until, _)| *until);
        if let Some(preview) = preview.as_deref_mut() {
            // After a pause, all others wait for the answer to the first one.
            preview.is_uncertain |= outbox.health.problem().is_some()
                || paused.is_some_and(|(until, _)| until >= now.millis);
        }
        TargetState {
            paused: paused.or_else(|| self.slow_wait(&mut outbox, facts, now, preview)),
        }
    }

    fn slow_wait(
        &self,
        outbox: &mut Outbox,
        facts: &MessageFacts,
        now: Time,
        mut preview: Option<&mut Rehearsal>,
    ) -> Option<(Millis, Reason)> {
        let is_preview = preview.is_some();
        let before = outbox.lane(facts.lane).count;
        let is_full = preview
            .as_deref_mut()
            .is_some_and(|preview| preview.fills(&self.hub, facts.lane, before));
        let is_slow = self.is_slow(outbox, facts.lane, now.instant);
        if !is_full && !is_slow {
            return None;
        }
        if let Some(preview) = preview.as_deref_mut() {
            preview.is_uncertain |= is_slow;
        }
        let limit = self.limit.as_ref();
        let limited = limit.map(|limit| limit.each(share_of(facts.lane)));
        // Until the target is warm, its pace can be only that of the first requests.
        let (pace, is_warm) = (outbox.health.pace(), outbox.health.is_warm());
        let is_limited = limited.is_some() && self.is_most(before) && (pace <= limited || !is_warm);
        let reason = match outbox.health.problem() {
            None if is_limited => Reason::SpeedLimit,
            _ => outbox.reason_now(now.instant),
        };
        let slowest = limited.max(pace);
        let (each, longest) = match reason {
            Reason::SpeedLimit => (limited, MAX_STEADY_WAIT),
            _ if self.is_stranger => (slowest, MAX_STEADY_WAIT),
            _ if is_warm => (slowest, MAX_SLOW_WAIT),
            _ => (slowest, SLOW_WAIT),
        };
        let known = &mut outbox.lane(facts.lane).backlog_until;
        let backlog_until = match preview {
            Some(preview) => {
                let known = known.unwrap_or(now.instant);
                preview.backlog_until.get_or_insert(known)
            }
            None => known.get_or_insert(now.instant),
        };
        let until = slow_until(backlog_until, before, each, longest, now);
        // A preview tells when the configured limit is certainly too much for a message.
        let is_too_late = reason == Reason::SpeedLimit && until >= facts.ends_at();
        if is_preview && is_too_late {
            return Some((until, reason));
        }
        Some((before_end(until, facts), reason))
    }

    /// Whether what the target has needs too long.
    fn is_slow(&self, outbox: &Outbox, lane: Lane, now: Instant) -> bool {
        let state = &outbox.lanes[lane as usize];
        let Some(full_since) = state.full_since else {
            return false;
        };
        if self.is_most(state.count) {
            return true;
        }
        let count = state.count.try_into().unwrap_or(u32::MAX);
        let time = outbox.health.pace().map(|each| each * count);
        now.duration_since(full_since) >= SLOW_AFTER && time.is_none_or(|time| time > SLOW_TIME)
    }

    /// Those that go out before the next one of this lane: urgent ones, and others.
    fn ready_before(&self, lane: Lane, now: Instant) -> (usize, usize) {
        let outbox = self.lock();
        let mut ready = outbox.lanes[..=lane as usize]
            .iter()
            .map(|lane| lane.ready(now));
        (ready.next().unwrap_or_default(), ready.sum())
    }

    /// Why messages of this lane should wait for a moment before they are loaded, if they should.
    pub(super) fn holds(&self, lane: Lane, now: Instant) -> Option<Reason> {
        let outbox = self.lock();
        let is_full = outbox.lanes[lane as usize].full_since.is_some();
        let is_held = is_full && !self.is_slow(&outbox, lane, now);
        is_held.then(|| outbox.reason_now(now))
    }

    /// Why the campaign feeder should pause feeding parts for this target: either the target is
    /// paused/unhealthy or its campaign lane is full. Unlike [`Self::holds`], this stays `Some`
    /// even when the target is slow so campaigns stop feeding instead of flooding `waiting`.
    pub(super) fn holds_campaign(&self, now: Instant) -> Option<Reason> {
        let outbox = self.lock();
        if let Some((_, reason)) = outbox.health.paused(now) {
            return Some(reason);
        }
        if let Some(reason) = outbox.holds_back(now) {
            return Some(reason);
        }
        let state = &outbox.lanes[Lane::Campaign as usize];
        if state.full_since.is_some() {
            let limited = self
                .limit
                .as_ref()
                .map(|limit| limit.each(Share::NotUrgent));
            let is_limited = limited.is_some()
                && self.is_most(state.count)
                && (outbox.health.pace() <= limited || !outbox.health.is_warm());
            return Some(if is_limited {
                Reason::SpeedLimit
            } else {
                outbox.reason_now(now)
            });
        }
        None
    }

    /// Takes over deliveries that are ready, or that only have to wait for a moment.
    pub(super) fn push(&self, deliveries: &mut Vec<Delivery>, now: Time, notes: &mut Vec<Note>) {
        let hub = &*self.hub;
        let mut outbox = self.lock();
        if hub.is_stopping() {
            for delivery in deliveries.drain(..) {
                delivery.give_back(now, hub, notes);
            }
            return;
        }
        if outbox.is_closed {
            for delivery in deliveries.drain(..) {
                let until = after(now, SLOW_WAIT);
                delivery.store_wait(until, Reason::ProviderBusy, None, now, hub, notes);
            }
            return;
        }
        outbox.last_used = now.instant;
        outbox.extend(deliveries.drain(..), now);
        self.settle(&mut outbox, now, notes);
        self.wake_for(&outbox);
    }

    /// Gives back everything that no connection has, because the node stops.
    pub(super) fn give_back(&self) {
        let now = Time::now();
        let mut notes = Vec::new();
        let mut outbox = self.lock();
        for mut delivery in outbox.drain() {
            let queued_at = delivery.queued_at.instant;
            delivery.explain_delay(now, || outbox.reason_since(queued_at));
            delivery.give_back(now, &self.hub, &mut notes);
        }
        drop(outbox);
        self.hub.inbox.add(&mut notes);
    }

    /// Does what only the time asks for.
    pub(super) fn look_after(&self, now: Time) {
        let hub = &*self.hub;
        if let Some(limit) = &self.limit {
            limit.share_between(hub.lease.nodes());
            self.most
                .store(most(self.is_stranger, Some(limit)), Relaxed);
        }
        let mut notes = Vec::new();
        let mut outbox = self.lock();
        if outbox.is_closed {
            return;
        }
        hub.metrics.connections(&self.key, self.connections());
        let device_waits = &mut outbox.device_waits;
        device_waits.retain(|_, (until, _)| *until > now.millis);
        self.look_at_access(&mut outbox, now);
        let before = now.instant - SWEEP_INTERVAL;
        if matches!(outbox.held, Some((until, Reason::SpeedLimit)) if until > before) {
            hub.metrics.throttled(&self.key, Reason::SpeedLimit);
        }
        if outbox.waiting() > 0 {
            if let Some(reason) = self.obstacle(&outbox, now) {
                outbox.held = Some((now.instant, reason));
            }
            self.end_old(&mut outbox, now, &mut notes);
        }
        self.settle(&mut outbox, now, &mut notes);
        self.wake_for(&outbox);
        drop(outbox);
        hub.inbox.add(&mut notes);
    }

    /// Pauses the target while there is no access token.
    fn look_at_access(&self, outbox: &mut Outbox, now: Time) {
        match *self.access.borrow() {
            AccessState::Failed(reason) => {
                if outbox.health.paused(now.instant).is_none() {
                    let until = now.instant + ACCESS_WAIT;
                    outbox.access_pause = Some(until);
                    outbox.health.begin_until(reason, until, now);
                    outbox.add_problem(reason);
                }
            }
            AccessState::Ready(_) => {
                let Some(until) = outbox.access_pause.take() else {
                    return;
                };
                let pause = outbox.health.paused(now.instant);
                // The provider can have asked for a longer one meanwhile.
                if pause.is_none_or(|(end, _)| end.instant == until) {
                    outbox.health.end();
                }
            }
            AccessState::Pending => {}
        }
    }

    /// Why nothing goes out now, when it is neither a pause nor a limit.
    fn obstacle(&self, outbox: &Outbox, now: Time) -> Option<Reason> {
        if !self.hub.lease.allows_tries() {
            return Some(Reason::ServerBusy);
        }
        if self.key.provider == crate::model::ProviderKind::Socket {
            return None;
        }
        let mut limits = outbox.lanes.iter().filter_map(|lane| lane.limited_until);
        if limits.any(|until| until > now.instant) {
            return None;
        }
        let count: usize = outbox.lanes.iter().map(|lane| lane.count).sum();
        let is_connected = self.connections().connections > 0 || count > outbox.waiting();
        (!is_connected || !self.has_access()).then_some(Reason::ProviderUnreachable)
    }

    /// Ends what expired, and drops what belongs to another node by now.
    fn end_old(&self, outbox: &mut Outbox, now: Time, notes: &mut Vec<Note>) {
        let node = self.hub.lease.node();
        for lane in Lane::ALL {
            let state = outbox.lane(*lane);
            // Without a connection, nobody else moves them to the queue.
            state.end_delays(now.instant);
            if !state
                .queue
                .iter()
                .any(|delivery| delivery.is_over(node, now))
            {
                continue;
            }
            let all = mem::take(&mut state.queue).into_iter();
            let (over, rest): (VecDeque<_>, _) =
                all.partition(|delivery| delivery.is_over(node, now));
            state.queue = rest;
            state.count -= over.len();
            for delivery in over {
                self.end(outbox, delivery, now, notes);
            }
        }
    }

    /// Ends a delivery that is over.
    fn end(&self, outbox: &Outbox, mut delivery: Delivery, now: Time, notes: &mut Vec<Note>) {
        let queued_at = delivery.queued_at.instant;
        delivery.explain_delay(now, || outbox.reason_since(queued_at));
        // Without an end it belongs to another node, which gets it from the table.
        if let Verdict::End { end, reason } = decide_message(&delivery.facts(), now.millis) {
            delivery.stop(end, reason, None, now, notes);
        }
    }

    /// Follows from a change of the outbox: stores everything that waits when a pause began, and tells
    /// the others.
    fn settle(&self, outbox: &mut Outbox, now: Time, notes: &mut Vec<Note>) {
        if outbox.is_closed {
            return;
        }
        let hub = &*self.hub;
        if let Some((until, reason)) = outbox.health.paused(now.instant) {
            let is_long = until.millis - now.millis > MAX_WAIT_IN_MEMORY;
            if is_long || reason == Reason::EndpointBlocked {
                for mut delivery in outbox.drain() {
                    // The reason from before the pause.
                    let queued_at = delivery.queued_at.instant;
                    delivery.explain_delay(now, || outbox.reason_since(queued_at));
                    delivery.store_wait(until.millis, reason, None, now, hub, notes);
                }
            }
            outbox.held = Some((until.instant, reason));
        }
        let problem = outbox.health.problem();
        if problem != outbox.logged_problem {
            outbox.logged_problem = problem;
            if let Some(reason) = problem {
                self.outage.record_failure(&reason);
            }
        }
        let pause = outbox.holds_back(now.instant);
        if pause != outbox.told_pause {
            outbox.told_pause = pause;
            hub.metrics.paused(&self.key, pause);
        }
        let mut is_full = false;
        let most = self.most.load(Relaxed);
        for lane in Lane::ALL {
            let state = outbox.lane(*lane);
            let was_full = state.full_since.is_some();
            if state.count >= level(hub, most, *lane, state.count) {
                state.full_since.get_or_insert(now.instant);
                is_full = true;
            } else {
                state.full_since = None;
            }
            match (was_full, state.full_since.is_some()) {
                (false, true) => {
                    hub.full.fetch_add(1, Relaxed);
                }
                (true, false) => {
                    hub.full.fetch_sub(1, Relaxed);
                    hub.room.notify_waiters();
                }
                _ => {}
            }
        }
        if outbox.lanes.iter().any(|lane| lane.count > 0) {
            outbox.health.begin_work(now.instant);
        } else {
            outbox.health.end_work(now.instant);
        }
        let has_trouble = is_full || problem.is_some() || !outbox.device_waits.is_empty();
        self.has_trouble.store(has_trouble, Relaxed);
    }

    /// Tells one connection of each kind that there is something. If it leaves some, it tells the next
    /// one.
    fn wake_for(&self, outbox: &Outbox) {
        if outbox.waiting() > 0 {
            self.wake.notify_one();
        }
        if outbox.lanes[Lane::Urgent as usize].waiting() > 0 {
            self.wake_urgent.notify_one();
        }
    }

    /// What happened since the last call.
    pub(super) fn news(&self) -> TargetNews {
        mem::take(&mut self.lock().news)
    }

    /// Adds external answer counts (such as Huawei delivery receipts) to this target's alert
    /// window.
    pub(super) fn record_answers(&self, counts: AnswerCounts) {
        self.lock().news.answers.add(&counts);
    }

    /// Since when nobody used it. `None` while it has deliveries.
    pub(super) fn idle_since(&self) -> Option<Instant> {
        let outbox = self.lock();
        let is_idle = outbox.lanes.iter().all(|lane| lane.count == 0);
        is_idle.then_some(outbox.last_used)
    }

    /// Ends its connections, if nothing came meanwhile.
    pub(super) fn close(&self) -> bool {
        let mut outbox = self.lock();
        outbox.is_closed = outbox.lanes.iter().all(|lane| lane.count == 0);
        if outbox.is_closed {
            let Hub {
                providers,
                metrics,
                full,
                ..
            } = &*self.hub;
            providers.access().forget(&self.key);
            self.handle.get().inspect(|handle| handle.close());
            // Nobody looks after it any more.
            metrics.paused(&self.key, None);
            metrics.connections(&self.key, ConnectionState::default());
            for lane in &mut outbox.lanes {
                if lane.full_since.take().is_some() {
                    full.fetch_sub(1, Relaxed);
                }
            }
        }
        outbox.is_closed
    }

    fn has_access(&self) -> bool {
        matches!(*self.access.borrow(), AccessState::Ready(_))
    }

    fn next(&self, only_urgent: bool) -> Next {
        let outbox = self.lock();
        let mut lanes = outbox.lanes.iter();
        if only_urgent {
            lanes = outbox.lanes[..=Lane::Urgent as usize].iter();
        }
        let now = Instant::now();
        let next_at = lanes.filter_map(|lane| lane.next_at(now)).min();
        let Some(next_at) = next_at.filter(|_| !self.hub.is_stopping()) else {
            return Next::Unknown;
        };
        if !self.hub.lease.allows_tries() {
            return Next::At(now + LEASE_CHECK_INTERVAL);
        }
        if !self.has_access() {
            return Next::WithAccess;
        }
        match outbox.health.allowance(now) {
            Allowance::At(until) => Next::At(until),
            Allowance::AfterAnswer => Next::Unknown,
            Allowance::One | Allowance::All if next_at <= now => Next::Now,
            Allowance::One | Allowance::All => Next::At(next_at),
        }
    }

    fn explain_delay(&self, delivery: &mut Delivery, now: Time) {
        let queued_at = delivery.queued_at.instant;
        delivery.explain_delay(now, || self.lock().reason_since(queued_at));
    }

    /// Nobody looked at its request, so that was no try. But the time since then needs a reason.
    fn take_back(&self, delivery: &mut Delivery, now: Time) {
        match delivery.sent_at.take() {
            Some(sent_at) => delivery.history.since = sent_at.millis,
            // The connection ended before it made the request.
            None => self.explain_delay(delivery, now),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Outbox> {
        locks::lock(&self.outbox)
    }
}

impl Work for TargetWork {
    type Job = Delivery;

    fn take(&self, free: usize, reserve: usize, deliveries: &mut Vec<Delivery>) {
        let hub = &*self.hub;
        if hub.is_stopping() || !hub.lease.allows_tries() || !self.has_access() {
            return;
        }
        let now = Time::now();
        let node = hub.lease.node();
        let mut notes = Vec::new();
        let mut outbox = self.lock();
        for lane in &mut outbox.lanes {
            lane.end_delays(now.instant);
        }
        let allowed = match outbox.health.allowance(now.instant) {
            Allowance::All => usize::MAX,
            Allowance::One => 1,
            Allowance::AfterAnswer | Allowance::At(_) => return,
        };
        let mut taken = 0;
        let mut has_more = false;
        for lane in Lane::ALL {
            let share = share_of(*lane);
            let free = match share {
                Share::All => free,
                Share::NotUrgent => free.saturating_sub(reserve),
            };
            outbox.lane(*lane).limited_until = None;
            let first = deliveries.len();
            while let Some(delivery) = outbox.lane(*lane).queue.front() {
                let is_over = delivery.is_over(node, now);
                if !is_over {
                    if taken >= free.min(allowed) {
                        has_more = true;
                        break;
                    }
                    let allows = |limit: &Meter| limit.take(1, share, now.instant);
                    if let Some(Err(until)) = self.limit.as_ref().map(allows) {
                        outbox.lane(*lane).limited_until = Some(until);
                        outbox.held = Some((until, Reason::SpeedLimit));
                        break;
                    }
                }
                let delivery = outbox.lane(*lane).queue.pop_front();
                let delivery = delivery.expect("it is the first one");
                if is_over {
                    outbox.lane(*lane).count -= 1;
                    self.end(&outbox, delivery, now, &mut notes);
                } else {
                    taken += 1;
                    deliveries.push(delivery);
                }
            }
            // Those that go out together waited for about the same time.
            if let Some(first) = deliveries
                .get(first)
                .filter(|first| first.history.tries == 0)
            {
                let since = first.tracked.message.id.created_at();
                let waited = (now.millis - since).max(0).unsigned_abs();
                hub.metrics.waited(*lane, Duration::from_millis(waited));
            }
        }
        if !notes.is_empty() {
            // Without those that are over, there can be room.
            self.settle(&mut outbox, now, &mut notes);
        }
        if allowed == 1 && taken == 1 {
            let generation = outbox.health.probe();
            if let Some(probe) = deliveries.last_mut() {
                probe.probe = Some(generation);
            }
        } else if has_more {
            self.wake_for(&outbox);
        }
        drop(outbox);
        hub.inbox.add(&mut notes);
    }

    async fn wanted(&self, only_urgent: bool) {
        let wake = if only_urgent {
            &self.wake_urgent
        } else {
            &self.wake
        };
        loop {
            let woken = wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            match self.next(only_urgent) {
                Next::Now => return,
                Next::Unknown => woken.await,
                Next::At(until) => tokio::select! {
                    () = woken => {}
                    () = sleep_until(until) => {}
                },
                Next::WithAccess => {
                    let mut access = self.access.clone();
                    let is_ready = |state: &AccessState| matches!(state, AccessState::Ready(_));
                    tokio::select! {
                        () = woken => {}
                        Ok(_) = access.wait_for(is_ready) => {}
                    }
                }
            }
        }
    }

    fn request(&self, delivery: &mut Delivery) -> Result<PushRequest, Refusal> {
        let now = Time::now();
        self.explain_delay(delivery, now);
        let AccessState::Ready(access) = &*self.access.borrow() else {
            delivery.lacks_access = true;
            return Err(Reason::CredentialsRefused.into());
        };
        let request = guarded(delivery.tracked.message.id, || {
            let provider = &self.provider;
            let is_confirmation = delivery.tracked.message.is_confirmation();
            let track = (!is_confirmation)
                .then(|| {
                    let tracking = self
                        .hub
                        .rules
                        .of(&delivery.tracked.message.app)
                        .tracking
                        .as_ref();
                    crate::tracking::token_of(
                        tracking,
                        &delivery.tracked.message,
                        &delivery.device,
                        delivery.position,
                    )
                })
                .flatten();
            let backend_sealed = (!is_confirmation)
                .then(|| {
                    delivery
                        .tracked
                        .message
                        .content
                        .extras
                        .as_deref()
                        .and_then(|extras| extras.sealed.get(&delivery.device.id))
                        .map(|blob| &**blob)
                })
                .flatten();
            let personal = Personal {
                track: track.as_ref().map(crate::tracking::TrackingToken::as_str),
                clears: if is_confirmation {
                    &[]
                } else {
                    clears::that_fit(
                        delivery.clears.as_deref().unwrap_or_default(),
                        &delivery.prepared,
                    )
                },
                activity_token: delivery.activity_token.as_deref(),
                sealed: backend_sealed,
            };
            provider.request(
                &delivery.prepared,
                &personal,
                &delivery.device,
                access,
                now.millis,
            )
        })?;
        delivery.sent_at = Some(now);
        Ok(request)
    }

    fn done(&self, deliveries: &mut Vec<(Delivery, Result<Answer, SendError>)>) {
        let hub = &*self.hub;
        let now = Time::now();
        let last_accepted = Some(self.last_accepted.load(Relaxed)).filter(|at| *at != Millis::MIN);
        let mut turn = Turn {
            notes: Vec::with_capacity(deliveries.len()),
            ..Turn::default()
        };
        for (mut delivery, result) in deliveries.drain(..) {
            if let Some(generation) = delivery.probe.take() {
                turn.ended_probes.push(generation);
            }
            if mem::take(&mut delivery.lacks_access) {
                turn.returned.push(delivery);
                continue;
            }
            if matches!(result, Err(SendError::NotProcessed)) {
                self.take_back(&mut delivery, now);
            }
            let has_answer = result.is_ok();
            let outcome = match result {
                Ok(answer) => {
                    let (provider, device) = (&self.provider, &delivery.device);
                    let read = || Ok(provider.outcome(&answer, device, last_accepted, now.millis));
                    let outcome = guarded(delivery.tracked.message.id, read);
                    outcome.unwrap_or_else(|refusal| outcome_of_error(SendError::Refused(refusal)))
                }
                Err(error) => outcome_of_error(error),
            };
            if let Some(took) = delivery.took(now) {
                let name = name_of(&outcome, has_answer);
                hub.metrics.provider_answered(self.key.provider, name, took);
            }
            turn.count(&delivery, &outcome, has_answer);
            let lane = delivery.lane() as usize;
            match outcome {
                Outcome::Accepted { provider_id } => {
                    turn.ended[lane] += 1;
                    delivery.accept(provider_id, now, &mut turn.notes);
                }
                Outcome::Failed { reason, answer, .. } => {
                    turn.ended[lane] += 1;
                    delivery.fail(reason, answer, now, &mut turn.notes);
                }
                outcome => turn.others.push((delivery, outcome)),
            }
        }
        if turn.has_accepted {
            self.last_accepted.store(now.millis, Relaxed);
            self.outage.record_success();
        }

        let mut outbox = self.lock();
        for (state, ended) in outbox.lanes.iter_mut().zip(turn.ended) {
            state.count -= ended;
        }
        self.learn(&mut outbox, &turn, now);
        let mut notes = turn.notes;
        for delivery in turn.returned.into_iter().rev() {
            outbox.lane(delivery.lane()).count -= 1;
            if hub.is_stopping() {
                delivery.give_back(now, hub, &mut notes);
            } else {
                outbox.send_first(delivery);
            }
        }
        for (delivery, outcome) in turn.others {
            outbox.lane(delivery.lane()).count -= 1;
            self.go_on(&mut outbox, delivery, outcome, now, &mut notes);
        }
        self.settle(&mut outbox, now, &mut notes);
        self.wake_for(&outbox);
        drop(outbox);
        hub.inbox.add(&mut notes);
    }

    fn unreachable(&self, error: SendError, retry_at: Instant) {
        // Then the others can go on.
        if self.connections().connections > 0 {
            return;
        }
        let now = Time::now();
        let reason = match error {
            SendError::Blocked => Reason::EndpointBlocked,
            _ => Reason::ProviderUnreachable,
        };
        if let SendError::Unreachable(problem) = error {
            self.outage.record_failure(&problem);
        }
        let mut notes = Vec::new();
        let mut outbox = self.lock();
        outbox.health.begin_until(reason, retry_at, now);
        outbox.add_problem(reason);
        self.settle(&mut outbox, now, &mut notes);
        drop(outbox);
        self.hub.inbox.add(&mut notes);
    }

    fn closed(&self, reason: &'static str) {
        self.hub.metrics.connection_closed(&self.key, reason);
    }
}
