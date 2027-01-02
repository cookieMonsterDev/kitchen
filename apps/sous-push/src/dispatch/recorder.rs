//! Collects results for a moment, and stores them together.

use std::{
    collections::{BTreeMap, VecDeque},
    future::pending,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use tokio::{
    sync::Notify,
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    Dispatcher, Records,
    guard::log_mistake,
    tracker::{Gone, GoneActivity, MAX_ROWS, Note, Tracked, What},
};
use crate::{
    locks,
    model::{AppName, MessageId, NodeId, ProviderKind, Status},
    reason::Reason,
    store::{GoneOutcome, Held, Results},
};

/// How long the first result waits for others.
const COLLECT_TIME: Duration = Duration::from_millis(25);

/// How long the first result of a message waits for the last one.
const PARTIAL_AFTER: Duration = Duration::from_secs(1);

/// What waits for the recorder. Its size is limited by the memory for deliveries.
#[derive(Default)]
pub struct Inbox {
    state: Mutex<State>,
    added: Notify,
}

#[derive(Default)]
struct State {
    notes: VecDeque<Note>,
    rows: usize,
}

impl Inbox {
    /// Takes all of `notes`.
    pub fn add(&self, notes: &mut Vec<Note>) {
        if notes.is_empty() {
            return;
        }
        let mut state = self.lock();
        let was_empty = state.notes.is_empty();
        let was_full = state.rows >= MAX_ROWS;
        state.rows += notes.iter().map(Note::rows).sum::<usize>();
        state.notes.extend(notes.drain(..));
        let is_full = state.rows >= MAX_ROWS;
        drop(state);
        if was_empty || is_full && !was_full {
            self.added.notify_waiters();
        }
    }

    /// Moves notes with at most [`MAX_ROWS`] rows into `batch`, but always one if there is one.
    pub fn take(&self, batch: &mut Vec<Note>) {
        let mut state = self.lock();
        let mut rows = 0;
        while let Some(note) = state.notes.front() {
            let more = note.rows();
            if rows + more > MAX_ROWS && !batch.is_empty() {
                break;
            }
            rows += more;
            batch.extend(state.notes.pop_front());
        }
        state.rows -= rows;
    }

    async fn filled(&self, is_filled: impl Fn(&State) -> bool) {
        loop {
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            if is_filled(&self.lock()) {
                return;
            }
            added.await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        locks::lock(&self.state)
    }
}

/// Messages with a first result, in the order of its time.
type Begun = VecDeque<(Instant, Weak<Tracked>)>;

impl<R: Records> Dispatcher<R> {
    /// Stores results until `over`. After `abort`, it does not insist on removing devices.
    pub(super) async fn record_results(&self, over: CancellationToken, abort: CancellationToken) {
        let inbox = &self.hub.inbox;
        let mut batch = Vec::new();
        let mut begun = Begun::new();
        loop {
            let partial_at = begun.front().map(|(at, _)| *at + PARTIAL_AFTER);
            let first_is_old = async {
                match partial_at {
                    Some(at) => sleep_until(at).await,
                    None => pending().await,
                }
            };
            tokio::select! {
                biased;
                () = inbox.filled(|state| !state.notes.is_empty()) => {
                    if !self.hub.is_stopping() {
                        let is_full = inbox.filled(|state| state.rows >= MAX_ROWS);
                        let _ = timeout(COLLECT_TIME, is_full).await;
                    }
                }
                () = first_is_old => {}
                () = over.cancelled() => return,
            }
            inbox.take(&mut batch);
            self.record_batch(&mut batch, &mut begun, &abort).await;
        }
    }

    async fn record_batch(
        &self,
        batch: &mut Vec<Note>,
        begun: &mut Begun,
        abort: &CancellationToken,
    ) {
        take_old_parts(begun, batch);
        let node = self.hub.lease.node();
        // The rows of the others belong to somebody else by now.
        batch.retain(|note| note.node == node);
        let mut results = Results::default();
        let mut gone = Vec::new();
        let mut gone_activities = Vec::new();
        let mut given_back = BTreeMap::<Reason, Held>::new();
        let mut all_stuck = Vec::new();
        let mut portions = Vec::with_capacity(batch.len());
        for note in batch.drain(..) {
            portions.push(note.portion);
            match note.what {
                What::Finished(finished) => results.finished.push(finished),
                What::Partial(partial) => results.partial.push(partial),
                What::Wait(wait, event) => {
                    results.waits.push(wait);
                    results.events.extend(event);
                }
                What::Postponed(batches) => results.postponed.extend(batches),
                What::GivenBack(held, reason) => {
                    let others = given_back.entry(reason).or_default();
                    others.messages.extend(held.messages);
                    others.waits.extend(held.waits);
                }
                What::Stuck(stuck) => all_stuck.push(stuck),
                What::Begun(tracked) => begun.push_back((Instant::now(), tracked)),
                What::Gone(one) => gone.push(*one),
                What::GoneActivity(one) => gone_activities.push(*one),
            }
        }
        self.store_results(results, node).await;
        for (reason, held) in given_back {
            if let Err(error) = self.records.release(node, held, reason).await {
                self.database_outages.record_failure(&error);
            }
        }
        for stuck in all_stuck {
            if let Err(error) = self.records.put_off(node, stuck).await {
                self.database_outages.record_failure(&error);
            }
        }
        self.end_gone(gone, node, abort).await;
        self.end_gone_activities(gone_activities, node, abort).await;
    }

    async fn store_results(&self, mut results: Results, node: NodeId) {
        if results.finished.is_empty()
            && results.partial.is_empty()
            && results.waits.is_empty()
            && results.postponed.is_empty()
        {
            return;
        }
        let has_postponed = !results.postponed.is_empty();
        results.keeps_events = self.event_sender.has_room();
        let results = Arc::new(results);
        match self.records.record(node, Arc::clone(&results)).await {
            Ok(recorded) => {
                self.count_finished(&results, &recorded.lost);
                self.event_sender.send(recorded.events);
                if has_postponed {
                    self.wake();
                }
                if !results.waits.is_empty()
                    && let Some(hook) = self.offline_stored.get()
                {
                    for wait in &results.waits {
                        if wait.reason == Reason::DeviceOffline
                            && !recorded.lost.contains(&wait.message.id)
                        {
                            hook(&wait.message.app, &wait.user, &wait.device);
                        }
                    }
                }
            }
            Err(error) => self.database_outages.record_failure(&error),
        }
    }

    /// Removes the devices that providers reported as gone, and ends their deliveries. That is stored
    /// later, after what came meanwhile.
    async fn end_gone(&self, gone: Vec<Gone>, node: NodeId, abort: &CancellationToken) {
        if gone.is_empty() {
            return;
        }
        let remove = || {
            let devices = gone.iter().map(|gone| gone.device.clone());
            self.records.remove_gone(devices.collect())
        };
        let Ok(answers) = self.insist(node, abort, remove).await else {
            // Their messages go back to the table, when they are dropped.
            return;
        };
        let mut notes = Vec::new();
        for (gone, answer) in gone.into_iter().zip(answers) {
            let Gone {
                mut delivery,
                answer: words,
                at,
                ..
            } = gone;
            let reason = match answer {
                GoneOutcome::Removed => Reason::DeviceGone,
                GoneOutcome::NewAddress(device) if !delivery.has_new_address => {
                    delivery.tell_wait(at, Reason::DeviceRegisteredAgain, None, Some(words));
                    delivery.has_new_address = true;
                    self.send_to_new_address(delivery, *device, &mut notes);
                    continue;
                }
                GoneOutcome::RegisteredAgain | GoneOutcome::NewAddress(_) => {
                    Reason::DeviceRegisteredAgain
                }
                GoneOutcome::NotRemoved => {
                    log_mistake(delivery.tracked.message.id);
                    Reason::InternalError
                }
            };
            delivery.fail(reason, Some(words), at, &mut notes);
        }
        self.hub.inbox.add(&mut notes);
    }

    /// Removes only the dead Live Activity token rows reported by APNs (`410`) and ends their
    /// deliveries with `activity_unknown`, never touching `devices` or emitting `device.removed`.
    async fn end_gone_activities(
        &self,
        gone: Vec<GoneActivity>,
        node: NodeId,
        abort: &CancellationToken,
    ) {
        if gone.is_empty() {
            return;
        }
        let remove = || {
            let tokens = gone.iter().map(|item| item.token.clone()).collect();
            self.records.remove_activity_tokens(tokens)
        };
        if self.insist(node, abort, remove).await.is_err() {
            return;
        }
        let mut notes = Vec::with_capacity(gone.len());
        for item in gone {
            item.delivery.fail(
                Reason::ActivityUnknown,
                Some(item.answer),
                item.at,
                &mut notes,
            );
        }
        self.hub.inbox.add(&mut notes);
    }

    /// Counts how deliveries ended, once for each batch and kind of end. Nothing is stored of the
    /// messages in `lost`.
    fn count_finished(&self, results: &Results, lost: &[MessageId]) {
        type Kind<'a> = (&'a AppName, Option<ProviderKind>, Status, Option<Reason>);
        let mut counts = Vec::<(Kind<'_>, u64)>::new();
        let finished = results.finished.iter();
        let finished = finished.map(|finished| (&finished.message, &finished.deliveries));
        let partial = results.partial.iter();
        let partial = partial.map(|partial| (&partial.message, &partial.deliveries));
        let ends = finished.chain(partial);
        for (message, deliveries) in ends.filter(|(message, _)| !lost.contains(&message.id)) {
            for ended in deliveries {
                let kind = (&message.app, ended.provider, ended.status, ended.reason);
                match counts.iter_mut().find(|(other, _)| *other == kind) {
                    Some((_, count)) => *count += 1,
                    None => counts.push((kind, 1)),
                }
            }
        }
        for ((app, provider, status, reason), count) in counts {
            let metrics = &self.hub.metrics;
            metrics.deliveries_finished(app, provider, status, reason, count);
        }
    }
}

/// Adds the results of messages that wait for others for too long, until the batch is full. It takes one
/// even if the batch was full before, so that they never wait for all that is in the inbox.
fn take_old_parts(begun: &mut Begun, batch: &mut Vec<Note>) {
    let mut rows: usize = batch.iter().map(Note::rows).sum();
    while let Some((at, tracked)) = begun.front() {
        if at.elapsed() < PARTIAL_AFTER {
            return;
        }
        let part = tracked.upgrade().and_then(|tracked| tracked.take_part());
        begun.pop_front();
        if let Some(part) = part {
            rows += part.rows();
            batch.push(part);
            if rows >= MAX_ROWS {
                return;
            }
        }
    }
}
