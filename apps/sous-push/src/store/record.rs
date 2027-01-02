//! What became of messages, stored in one transaction for up to 1,000 deliveries.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, MutexGuard},
};

use futures_util::FutureExt;
use sqlx::{AnyConnection, Row};
use tracing::{error, warn};

use super::{
    HandledBefore, Queue, Store, StoreError,
    campaigns::upsert_campaign_counts,
    engine::Engine,
    events::insert_events,
    fallback,
    finish::{self, Change, Complete, Completed, Counted, Deliveries, push_result},
    load::read_ids,
    row,
    rows::Rows,
    sql,
};
use crate::{
    campaigns::{compact_positions, postponed::PostponedBatch},
    locks::lock,
    message::{Counts, Ended, Message, Positions, end_of},
    model::{
        CampaignId, EventBatchId, Hex, MessageId, Millis, NodeId, ProviderKind, ReplaceId, Status,
        now,
    },
    reason::Reason,
    story::Story,
    telemetry::CommitKind,
    webhooks::{Event, EventBatch, EventBuilder, MessageEnded, batches},
};

/// The results of a short time. The store adds the events of messages that finish with them.
#[derive(Default)]
pub struct Results {
    pub finished: Vec<Finished>,
    pub partial: Vec<Partial>,
    pub waits: Vec<NewWait>,
    /// Delayed campaign batches grouped by wake-up time (inserted into `open_messages` in the
    /// same transaction that marks their positions as `done` in the original batch).
    pub postponed: Vec<PostponedBatch>,
    /// Those that the dispatcher knows of, such as `message.delayed`.
    pub events: Vec<Event>,
    /// Whether this node sends the events at once. Otherwise they are stored without a lease.
    pub keeps_events: bool,
}

/// A message whose deliveries have all ended since this node took it, and of which nothing ended or
/// waited before.
#[derive(Clone)]
pub struct Finished {
    pub message: Arc<Message>,
    pub finished_at: Millis,
    pub deliveries: Vec<Ended>,
}

impl Finished {
    pub fn counts(&self) -> Counts {
        Counts::of(&self.deliveries)
    }

    pub fn end(&self) -> (Status, Option<Reason>) {
        end_of(
            self.deliveries
                .iter()
                .map(|ended| (ended.status, ended.reason)),
        )
    }
}

/// Some deliveries of a message. The store counts them, and finishes the message when nothing else
/// waits or is on its way.
#[derive(Clone)]
pub struct Partial {
    pub message: Arc<Message>,
    pub deliveries: Vec<Ended>,
    /// Whether the deliveries came from [`Store::take_waiting`], so that their rows are deleted. For a
    /// whole user, this has all deliveries that came from the row.
    pub were_waiting: bool,
    /// Whether this node has nothing more to do for the message besides rows in `waiting`. It means
    /// nothing for deliveries that waited, because they do not need the lease of the message.
    pub gives_up_lease: bool,
}

/// A delivery that has to wait. It becomes a row of `waiting`, or changes the one that it was.
#[derive(Clone)]
pub struct NewWait {
    pub message: Arc<Message>,
    pub user: Box<str>,
    /// Empty when the whole user waits.
    pub device: Box<str>,
    pub provider: Option<ProviderKind>,
    pub due_at: Millis,
    pub reason: Reason,
    /// The tries so far.
    pub tries: u32,
    /// With the entry of this wait.
    pub story: Story,
    /// Whether it came from [`Store::take_waiting`], so that it is not counted again.
    pub was_waiting: bool,
}

/// A delivery whose wait is over.
#[derive(Debug)]
pub struct DueWait {
    /// It names only this recipient.
    pub message: Arc<Message>,
    pub user: Box<str>,
    pub device: Box<str>,
    /// `Some` when a specific device waited (it has already passed user rules 4–10); `None` when
    /// the whole user waited (or the device was unreadable).
    pub provider: Option<ProviderKind>,
    /// The tries so far.
    pub tries: u32,
    pub story: Story,
}

#[derive(Clone, Debug, Default)]
pub struct Recorded {
    /// Messages of which nothing was stored. Another node has their lease and sends them again, or their
    /// results can never be stored.
    pub lost: Vec<MessageId>,
    /// For the sender, when `keeps_events` was set.
    pub events: Vec<EventBatch>,
}

impl Store {
    /// Stores what became of messages that this node had under the number `node`. Tries again until the
    /// results are stored or the lease is lost, because nobody else has them. When that can never work,
    /// only those of the messages that are the cause are left out. An error means that it is closed.
    pub async fn record(
        &self,
        node: NodeId,
        results: Arc<Results>,
    ) -> Result<Recorded, StoreError> {
        let mut recorded = Recorded::default();
        let mut closed_campaigns = BTreeSet::new();
        let mut parts = vec![Arc::clone(&results)];
        while let Some(part) = parts.pop() {
            // It also panics outside of the writer, while it makes the parameters.
            let stored = AssertUnwindSafe(self.record_part(node, Arc::clone(&part))).catch_unwind();
            let error = match stored.await.unwrap_or(Err(StoreError::Panicked)) {
                Ok((stored, campaigns)) => {
                    recorded.lost.extend(stored.lost);
                    recorded.events.extend(stored.events);
                    closed_campaigns.extend(campaigns);
                    continue;
                }
                Err(error) if error.is_hopeless() => error,
                Err(error) => return Err(error),
            };
            let smaller = part.split();
            if !smaller.is_empty() {
                parts.extend(smaller.into_iter().map(Arc::new));
                continue;
            }
            let messages = part.messages();
            let message_id = messages.first().map(ToString::to_string);
            error!(message_id, %error, "a result cannot be stored, so it is left out");
            recorded.lost.extend(messages);
        }
        // Completion detection runs AFTER the commit that deleted campaign batches, never inside
        // it, so concurrent nodes deleting their last batches cannot miss each other.
        if !closed_campaigns.is_empty() {
            let ids: Vec<CampaignId> = closed_campaigns.into_iter().collect();
            let _ = self.finish_campaigns_of(&ids).await;
        }
        // Apply any early tracking reports that arrived before the `deliveries` rows were stored.
        // Zero overhead on the normal path (single relaxed atomic load when empty).
        if self.pending_tracking.has_any() {
            let lost: BTreeSet<MessageId> = recorded.lost.iter().copied().collect();
            let direct_ids: Vec<MessageId> = results
                .finished
                .iter()
                .map(|f| &f.message)
                .chain(results.partial.iter().map(|p| &p.message))
                .filter(|m| m.campaign.is_none() && !lost.contains(&m.id))
                .map(|m| m.id)
                .collect();
            self.flush_pending_tracking(&direct_ids).await;
        }
        Ok(recorded)
    }

    /// An error means that something of these results can never be stored, or that the database is
    /// closed. Then nothing is stored.
    async fn record_part(
        &self,
        node: NodeId,
        results: Arc<Results>,
    ) -> Result<(Recorded, BTreeSet<CampaignId>), StoreError> {
        let builder = self.events.clone();
        let changes = Changes::of(&results, &builder, &BTreeSet::new(), None);
        let recording = Arc::new(Recording {
            engine: self.engine,
            node,
            builder,
            results,
            changes,
            last: Mutex::default(),
        });
        let write = |is_checked, is_repeated| {
            let input = (Arc::clone(&recording), is_checked, is_repeated);
            self.writer.run_as(
                Queue::Record,
                CommitKind::Record,
                |(_, _, rows)| *rows,
                |_| {},
                input,
                |(recording, is_checked, is_repeated), connection| {
                    Box::pin(recording.write(connection, *is_checked, *is_repeated))
                },
            )
        };
        let recorded = self.insist(node, |is_repeated| async move {
            match write(is_repeated, is_repeated).await {
                // Something is not as this node knows it, such as a lost lease.
                Err(StoreError::Refused(_)) if !is_repeated => write(true, false).await,
                result => result,
            }
        });
        let (recorded, campaigns) = recorded.await?.map_or_else(
            || {
                (
                    Recorded {
                        lost: recording.results.messages().into_iter().collect(),
                        events: Vec::new(),
                    },
                    BTreeSet::new(),
                )
            },
            |(recorded, campaigns, _)| (recorded, campaigns),
        );
        if !recorded.lost.is_empty() {
            let messages = recorded.lost.len();
            warn!(
                messages,
                "dropped results, because this node lost its lease"
            );
        }
        Ok((recorded, campaigns))
    }
}

impl Results {
    fn messages(&self) -> BTreeSet<MessageId> {
        let finished = self.finished.iter().map(|finished| &finished.message);
        let partial = self.partial.iter().map(|partial| &partial.message);
        let waits = self.waits.iter().map(|wait| &wait.message);
        let postponed = self.postponed.iter().map(|batch| &batch.source);
        let messages = finished.chain(partial).chain(waits).chain(postponed);
        messages.map(|message| message.id).collect()
    }

    /// Two halves of the messages, and the events of the dispatcher alone. Nothing when it is as small
    /// as possible.
    fn split(&self) -> Vec<Self> {
        let messages = Vec::from_iter(self.messages());
        let mut parts = Vec::new();
        if messages.is_empty() || (messages.len() == 1 && self.events.is_empty()) {
            return parts;
        }
        if !self.events.is_empty() {
            parts.push(Self {
                events: self.events.clone(),
                ..Self::default()
            });
        }
        for messages in messages.chunks(messages.len().div_ceil(2)) {
            let has = |message: &Message| messages.binary_search(&message.id).is_ok();
            let finished = self.finished.iter().filter(|it| has(&it.message));
            let partial = self.partial.iter().filter(|it| has(&it.message));
            let waits = self.waits.iter().filter(|it| has(&it.message));
            let postponed = self.postponed.iter().filter(|it| has(&it.source));
            parts.push(Self {
                finished: finished.cloned().collect(),
                partial: partial.cloned().collect(),
                waits: waits.cloned().collect(),
                postponed: postponed.cloned().collect(),
                events: Vec::new(),
                ..*self
            });
        }
        parts
    }

    /// The deliveries of messages that did not finish at once.
    fn deliveries_of(&self, messages: &[Complete]) -> Deliveries<'_> {
        let mut deliveries: Deliveries<'_> = messages
            .iter()
            .map(|message| (message.id, Cow::default()))
            .collect();
        for partial in self.partial.iter().filter(|_| !messages.is_empty()) {
            let Some(known) = deliveries.get_mut(&partial.message.id) else {
                continue;
            };
            if known.is_empty() {
                *known = Cow::Borrowed(&partial.deliveries);
            } else {
                known.to_mut().extend_from_slice(&partial.deliveries);
            }
        }
        deliveries
    }
}

/// The key of a delivery that makes older ones obsolete. One that is obsolete itself leaves that to the
/// newer one.
fn replaces(message: &Message, ended: &Ended) -> Option<ReplaceId> {
    let is_replaced = ended.status == Status::Replaced;
    message.replace_id.filter(|_| !is_replaced)
}

/// The row of `waiting` that a delivery had. The message of a wait names only this recipient.
fn waits_of(message: &Message) -> impl Iterator<Item = (MessageId, &str, &str)> {
    let id = message.id;
    message.recipients.iter().map(move |recipient| {
        let device = recipient.device.as_deref().unwrap_or_default();
        (id, &*recipient.user, device)
    })
}

/// How a lost-answer retry verifies whether a campaign-only transaction committed.
#[derive(Clone)]
enum CampaignProbe {
    /// A `Finished` campaign batch was deleted from `open_messages`.
    Deleted(MessageId),
    /// A non-waiting `Partial` campaign batch appended `position` to `open_messages.done`.
    DonePosition(MessageId, u16),
    /// A `were_waiting` `Partial` deleted a `waiting` row.
    DeletedWait(MessageId, Box<str>, Box<str>),
}

/// Maps `(user, device)` -> position in `message.recipients` for a campaign batch.
fn recipient_positions(message: &Message) -> HashMap<(&str, &str), u16> {
    message
        .recipients
        .iter()
        .enumerate()
        .filter_map(|(index, recipient)| {
            let pos = u16::try_from(index).ok()?;
            let device = recipient.device.as_deref().unwrap_or_default();
            Some(((&*recipient.user, device), pos))
        })
        .collect()
}

/// The parameters of the statements.
struct Changes {
    /// IDs of messages that are finished.
    closed: Rows,
    history: Rows,
    results: Rows,
    /// Of messages that are not finished at once, or that finish with the last wait.
    messages: BTreeMap<MessageId, Change>,
    ended_waits: Rows,
    new_waits: Rows,
    /// Postponed campaign batches to insert into `open_messages`.
    postponed: Rows,
    /// Aggregated counts for campaign batches (no rows in `deliveries` or `messages`).
    campaign_counts: BTreeMap<(CampaignId, Status, Option<Reason>), u64>,
    /// Campaigns whose `Finished` batch is closed by `closed`.
    closed_campaigns: BTreeSet<CampaignId>,
    /// Probe for lost-answer retry when a transaction carries only campaign results.
    campaign_probe: Option<CampaignProbe>,
    events: Vec<EventBatch>,
    fallbacks: fallback::Starts,
}

impl Changes {
    /// Leaves out the messages whose lease is `lost`. `seen` has the deliveries that ended or wait
    /// already, when that was checked, and they are left out too.
    fn of(
        results: &Results,
        builder: &EventBuilder,
        lost: &BTreeSet<MessageId>,
        mut seen: Option<HandledBefore>,
    ) -> Self {
        let mut closed = Vec::with_capacity(results.finished.len());
        let mut completed = Completed::default();
        let mut rows = Rows::default();
        let mut messages: BTreeMap<MessageId, Change> = BTreeMap::new();
        let mut ended_waits = BTreeSet::new();
        let mut new_waits = Rows::default();
        let mut postponed_rows = Rows::default();
        let mut campaign_counts: BTreeMap<(CampaignId, Status, Option<Reason>), u64> =
            BTreeMap::new();
        let mut closed_campaigns = BTreeSet::new();
        let mut campaign_probe = None;
        let mut fallbacks = fallback::Starts::default();
        let mut done_positions: BTreeMap<MessageId, Vec<u16>> = BTreeMap::new();
        let mut pos_maps: HashMap<MessageId, HashMap<(&str, &str), u16>> = HashMap::new();
        let mut is_new = |id: MessageId, user: &str, device: &str| {
            seen.as_mut()
                .is_none_or(|seen| seen.insert((id, user.into(), device.into())))
        };

        let is_held = |message: &Message| !lost.contains(&message.id);
        for finished in results.finished.iter().filter(|it| is_held(&it.message)) {
            let message = &finished.message;
            closed.push(message.id);
            if let Some(campaign) = message.campaign {
                closed_campaigns.insert(campaign.id);
                campaign_probe.get_or_insert(CampaignProbe::Deleted(message.id));
                for ended in &finished.deliveries {
                    if is_new(message.id, &ended.user, &ended.device) {
                        *campaign_counts
                            .entry((campaign.id, ended.status, ended.reason))
                            .or_default() += 1;
                    }
                }
                continue;
            }
            if message.is_confirmation() {
                campaign_probe.get_or_insert(CampaignProbe::Deleted(message.id));
                continue;
            }
            fallbacks.add_finished(builder, message, &finished.deliveries);
            let (status, reason) = finished.end();
            for ended in &finished.deliveries {
                if is_new(message.id, &ended.user, &ended.device) {
                    push_result(&mut rows, message.id, ended, replaces(message, ended));
                }
            }
            let ended = MessageEnded {
                id: message.id,
                app: &message.app,
                lane: message.lane,
                status,
                reason,
                recipients: message.recipients.len() as u32,
                counts: finished.counts(),
                finished_at: finished.finished_at,
                deliveries: &finished.deliveries,
                traceparent: message.traceparent.as_deref(),
            };
            let (category, urgency) = (message.category.as_deref(), message.urgency.number());
            completed.add(builder, &ended, category, urgency, &message.story);
        }
        for partial in results.partial.iter().filter(|it| is_held(&it.message)) {
            let id = partial.message.id;
            let change = messages.entry(id).or_default();
            if partial.were_waiting {
                ended_waits.extend(waits_of(&partial.message));
            } else {
                change.is_held = true;
                change.is_done |= partial.gives_up_lease;
            }
            if let Some(campaign) = partial.message.campaign {
                if partial.were_waiting {
                    if let Some((mid, user, device)) = waits_of(&partial.message).next() {
                        campaign_probe.get_or_insert(CampaignProbe::DeletedWait(
                            mid,
                            user.into(),
                            device.into(),
                        ));
                    }
                    for ended in &partial.deliveries {
                        if is_new(id, &ended.user, &ended.device) {
                            change.counts.add(ended.status);
                            *campaign_counts
                                .entry((campaign.id, ended.status, ended.reason))
                                .or_default() += 1;
                        }
                    }
                } else {
                    let positions = pos_maps
                        .entry(id)
                        .or_insert_with(|| recipient_positions(&partial.message));
                    for ended in &partial.deliveries {
                        let pos = positions.get(&(&*ended.user, &*ended.device)).copied();
                        if pos.is_some_and(|pos| partial.message.done.contains(pos)) {
                            continue;
                        }
                        if is_new(id, &ended.user, &ended.device) {
                            change.counts.add(ended.status);
                            *campaign_counts
                                .entry((campaign.id, ended.status, ended.reason))
                                .or_default() += 1;
                            if let Some(pos) = pos {
                                done_positions.entry(id).or_default().push(pos);
                                campaign_probe.get_or_insert(CampaignProbe::DonePosition(id, pos));
                            }
                        }
                    }
                }
                continue;
            }
            if partial.message.is_confirmation() {
                if partial.were_waiting
                    && let Some((mid, user, device)) = waits_of(&partial.message).next()
                {
                    campaign_probe.get_or_insert(CampaignProbe::DeletedWait(
                        mid,
                        user.into(),
                        device.into(),
                    ));
                }
                for ended in &partial.deliveries {
                    if is_new(id, &ended.user, &ended.device) {
                        change.counts.add(ended.status);
                    }
                }
                continue;
            }
            for ended in &partial.deliveries {
                if is_new(id, &ended.user, &ended.device) {
                    change.counts.add(ended.status);
                    push_result(&mut rows, id, ended, replaces(&partial.message, ended));
                    fallbacks.add_ended(builder, &partial.message, ended);
                }
            }
        }
        for wait in results.waits.iter().filter(|it| is_held(&it.message)) {
            let id = wait.message.id;
            let change = messages.entry(id).or_default();
            if wait.was_waiting {
                ended_waits.extend(waits_of(&wait.message));
            } else {
                change.is_held = true;
            }
            if is_new(id, &wait.user, &wait.device) {
                change.waiting += 1;
                // The time to open a message does not begin before a rule lets it go.
                if wait.provider.is_some() {
                    fallbacks.add_wait(builder, &wait.message, &wait.user, now());
                }
                if wait.message.campaign.is_some() && !wait.was_waiting {
                    let positions = pos_maps
                        .entry(id)
                        .or_insert_with(|| recipient_positions(&wait.message));
                    if let Some(&pos) = positions.get(&(&*wait.user, &*wait.device)) {
                        done_positions.entry(id).or_default().push(pos);
                    }
                }
                new_waits.push(&(
                    id.hex(),
                    &wait.user,
                    &wait.device,
                    wait.provider.map(ProviderKind::number),
                    wait.message.lane.number(),
                    wait.due_at,
                    wait.reason.code(),
                    wait.tries,
                    wait.message.replace_id.map(|id| Hex::of(&id.0)),
                    &wait.story,
                ));
            }
        }
        let postponed_at = now();
        let first_postponed = (!results.postponed.is_empty()).then(MessageId::new);
        let mut postponed_seq = 0_u32;
        for batch in results.postponed.iter().filter(|it| is_held(&it.source)) {
            let Some(campaign) = batch.source.campaign else {
                continue;
            };
            let id = batch.source.id;
            let positions = pos_maps
                .entry(id)
                .or_insert_with(|| recipient_positions(&batch.source));
            let mut kept = Vec::with_capacity(batch.recipients.len());
            for recipient in &batch.recipients {
                let device = recipient.device.as_deref().unwrap_or_default();
                let pos = positions.get(&(&*recipient.user, device)).copied();
                if pos.is_some_and(|pos| batch.source.done.contains(pos)) {
                    continue;
                }
                if is_new(id, &recipient.user, device) {
                    if let Some(pos) = pos {
                        done_positions.entry(id).or_default().push(pos);
                        campaign_probe.get_or_insert(CampaignProbe::DonePosition(id, pos));
                    }
                    kept.push(recipient);
                }
            }
            if kept.is_empty() {
                continue;
            }
            messages.entry(id).or_default().is_held = true;
            let new_id = first_postponed
                .expect("non-empty postponed list")
                .nth(postponed_seq);
            postponed_seq += 1;
            postponed_rows.push(&(
                new_id.hex(),
                &batch.source.app,
                batch.due_at,
                &kept,
                kept.len(),
                &batch.source.category,
                batch.source.urgency.number(),
                batch.source.expires_at,
                &batch.source.content,
                batch.source.replace_id.map(|rid| Hex::of(&rid.0)),
                batch.source.options.as_deref(),
                campaign.id.hex(),
                batch.reason.code(),
                postponed_at,
            ));
        }
        for (id, positions) in done_positions {
            let compact = compact_positions(positions);
            if !compact.is_empty() {
                messages.entry(id).or_default().done_append = Some(compact);
            }
        }
        // This also locks the message of a delivery that waits once more, so that a request that stops the
        // message finds the new row.
        for (id, ..) in &ended_waits {
            messages.entry(*id).or_default().waiting -= 1;
        }
        // In this order, two nodes never wait for each other.
        closed.sort_unstable();
        let mut events = results.events.clone();
        events.append(&mut completed.events);
        Self {
            closed: Rows::of(closed.into_iter().map(MessageId::hex)),
            history: completed.history,
            results: rows,
            messages,
            ended_waits: Rows::of_waits(&ended_waits),
            new_waits,
            postponed: postponed_rows,
            campaign_counts,
            closed_campaigns,
            campaign_probe,
            events: batches(events, now()),
            fallbacks,
        }
    }
}

/// The results while the store tries to write them.
struct Recording {
    engine: Engine,
    node: NodeId,
    builder: EventBuilder,
    results: Arc<Results>,
    /// When nothing is lost.
    changes: Changes,
    /// What the last transaction stored, in case that nobody knows whether it was committed.
    last: Mutex<Last>,
}

/// What a transaction stored.
#[derive(Clone, Default)]
struct Last {
    recorded: Recorded,
    campaigns: BTreeSet<CampaignId>,
    campaign_probe: Option<CampaignProbe>,
    /// Also of batches that this node does not send.
    batch: Option<EventBatchId>,
}

impl Recording {
    fn last(&self) -> MutexGuard<'_, Last> {
        lock(&self.last)
    }

    /// Stores the results. When one of them does not fit to the database, this fails, or leaves it out
    /// when it `is_checked`. When it `is_repeated`, the transaction before may have been committed.
    async fn write(
        &self,
        connection: &mut AnyConnection,
        is_checked: bool,
        is_repeated: bool,
    ) -> sqlx::Result<(Recorded, BTreeSet<CampaignId>, usize)> {
        if !is_checked {
            return self
                .store(connection, &self.changes, &BTreeSet::new())
                .await;
        }
        let lost = self.find_lost(connection).await?;
        if is_repeated {
            let last = self.last().clone();
            if self.is_stored(connection, &last).await? {
                return Ok((last.recorded, last.campaigns, 0));
            }
        }
        let open = self.results.messages();
        if open.is_empty() {
            // With the same IDs, the receiver knows events that another node has delivered already.
            return self.store(connection, &self.changes, &lost).await;
        }
        let open = Rows::of(open.difference(&lost).map(|id| id.hex()));
        let query = sqlx::query(sql::HANDLED_BEFORE.text(self.engine)).bind(open.text());
        let mut seen: HandledBefore = read_ids(&query.fetch_one(&mut *connection).await?)?
            .into_iter()
            .collect();
        for (id, user, device) in self.waits() {
            seen.remove(&(id, user.into(), device.into()));
        }
        let changes = Changes::of(&self.results, &self.builder, &lost, Some(seen));
        self.store(connection, &changes, &lost).await
    }

    /// The rows of `waiting` that the results had.
    fn waits(&self) -> BTreeSet<(MessageId, &str, &str)> {
        let Results { partial, waits, .. } = &*self.results;
        let partial = partial.iter().filter(|partial| partial.were_waiting);
        let waits = waits.iter().filter(|wait| wait.was_waiting);
        let messages = partial
            .map(|partial| &partial.message)
            .chain(waits.map(|wait| &wait.message));
        messages.flat_map(|message| waits_of(message)).collect()
    }

    /// The messages of which this node does not hold everything that the results are about. Its lease
    /// ended, so another node releases the rest.
    async fn find_lost(&self, connection: &mut AnyConnection) -> sqlx::Result<BTreeSet<MessageId>> {
        let messages = self.results.messages();
        let ids = Rows::of(messages.iter().map(|id| id.hex()));
        let query = sqlx::query(sql::LOCK.text(self.engine))
            .bind(ids.text())
            .bind(self.node);
        let mut open = BTreeMap::new();
        for message in &query.fetch_all(&mut *connection).await? {
            let is_held: i64 = row::number(message, 1)?;
            open.insert(row::message_id(message, 0)?, is_held == 1);
        }
        let results = &self.results;
        let finished = results.finished.iter().map(|it| (&it.message, true));
        let partial = results
            .partial
            .iter()
            .map(|it| (&it.message, !it.were_waiting));
        let waits = results
            .waits
            .iter()
            .map(|it| (&it.message, !it.was_waiting));
        let postponed = results.postponed.iter().map(|it| (&it.source, true));
        let mut lost: BTreeSet<_> = finished
            .chain(partial)
            .chain(waits)
            .chain(postponed)
            .filter(|(message, needs_lease)| match open.get(&message.id) {
                Some(is_held) => *needs_lease && !is_held,
                None => true,
            })
            .map(|(message, _)| message.id)
            .collect();

        let waits = self.waits();
        if !waits.is_empty() {
            let rows = Rows::of_waits(&waits);
            let query = sqlx::query(sql::LOCK_WAITS.text(self.engine))
                .bind(rows.text())
                .bind(self.node);
            let rows = query.fetch_all(connection).await?;
            let mut held = BTreeSet::new();
            for wait in &rows {
                if row::number::<i64>(wait, 3)? == 1 {
                    let (user, device) = (wait.try_get(1)?, wait.try_get(2)?);
                    held.insert((row::message_id(wait, 0)?, user, device));
                }
            }
            lost.extend(waits.difference(&held).map(|(id, ..)| *id));
        }
        Ok(lost)
    }

    /// Whether the last transaction was committed: whether something that only it can have stored is
    /// there.
    async fn is_stored(&self, connection: &mut AnyConnection, last: &Last) -> sqlx::Result<bool> {
        let was_held = |message: &Message| !last.recorded.lost.contains(&message.id);
        let finished = self.results.finished.iter();
        let finished = finished
            .filter(|finished| finished.message.campaign.is_none())
            .map(|finished| (&finished.message, &finished.deliveries));
        let partial = self.results.partial.iter();
        let partial = partial
            .filter(|partial| partial.message.campaign.is_none())
            .map(|partial| (&partial.message, &partial.deliveries));
        let mut ended = finished
            .chain(partial)
            .filter(|(message, _)| was_held(message))
            .filter_map(|(message, deliveries)| Some((message.id, deliveries.first()?)));
        let mut waits = self
            .results
            .waits
            .iter()
            .filter(|wait| was_held(&wait.message));
        // The batches of events come last, because another node may have delivered them already.
        if let Some((id, ended)) = ended.next() {
            let query = sqlx::query(
                "SELECT 1 FROM deliveries \
                 WHERE message_id = $1 AND user_id = $2 AND device_id = $3 AND finished_at = $4",
            )
            .bind(id.0.to_vec())
            .bind(&*ended.user)
            .bind(&*ended.device)
            .bind(ended.finished_at);
            return Ok(query.fetch_optional(connection).await?.is_some());
        }
        if let Some(wait) = waits.next() {
            let query = sqlx::query(
                "SELECT 1 FROM waiting \
                 WHERE message_id = $1 AND user_id = $2 AND device_id = $3 AND due_at = $4",
            )
            .bind(wait.message.id.0.to_vec())
            .bind(&*wait.user)
            .bind(&*wait.device)
            .bind(wait.due_at);
            return Ok(query.fetch_optional(connection).await?.is_some());
        }
        if let Some(probe) = &last.campaign_probe {
            match probe {
                CampaignProbe::Deleted(id) => {
                    let lease_alive =
                        sqlx::query("SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0")
                            .bind(self.node)
                            .fetch_optional(&mut *connection)
                            .await?
                            .is_some();
                    if lease_alive {
                        let open = sqlx::query("SELECT 1 FROM open_messages WHERE id = $1")
                            .bind(id.0.to_vec())
                            .fetch_optional(connection)
                            .await?;
                        return Ok(open.is_none());
                    }
                    return Ok(false);
                }
                CampaignProbe::DonePosition(id, pos) => {
                    let row = sqlx::query("SELECT done FROM open_messages WHERE id = $1")
                        .bind(id.0.to_vec())
                        .fetch_optional(connection)
                        .await?;
                    return Ok(match row {
                        None => true,
                        Some(row) => Positions::parse(row.try_get(0)?).contains(*pos),
                    });
                }
                CampaignProbe::DeletedWait(id, user, device) => {
                    let row = sqlx::query(
                        "SELECT 1 FROM waiting \
                         WHERE message_id = $1 AND user_id = $2 AND device_id = $3",
                    )
                    .bind(id.0.to_vec())
                    .bind(&**user)
                    .bind(&**device)
                    .fetch_optional(connection)
                    .await?;
                    return Ok(row.is_none());
                }
            }
        }
        if let Some(batch) = last.batch {
            let query =
                sqlx::query("SELECT 1 FROM event_batches WHERE id = $1").bind(batch.0.to_vec());
            return Ok(query.fetch_optional(connection).await?.is_some());
        }
        Ok(false)
    }

    /// Messages come before the rows of `waiting`, like in all transactions, so that two nodes never
    /// wait for each other.
    async fn store(
        &self,
        connection: &mut AnyConnection,
        changes: &Changes,
        lost: &BTreeSet<MessageId>,
    ) -> sqlx::Result<(Recorded, BTreeSet<CampaignId>, usize)> {
        let (engine, node) = (self.engine, self.node);
        finish::close(connection, engine, &changes.closed, Some(node)).await?;
        let Counted { complete, .. } =
            finish::count(connection, engine, &changes.messages, Some(node)).await?;
        changes
            .fallbacks
            .store(connection, engine, &self.builder)
            .await?;
        if !changes.ended_waits.is_empty() {
            let query = sqlx::query(sql::END_WAITS.text(engine))
                .bind(changes.ended_waits.text())
                .bind(node);
            let ended = query.fetch_all(&mut *connection).await?.len();
            row::expect(ended as u64, changes.ended_waits.count())?;
        }
        finish::insert(
            connection,
            sql::STORE_WAITS.text(engine),
            &changes.new_waits,
        )
        .await?;
        finish::insert(
            connection,
            sql::INSERT_POSTPONED_BATCHES.text(engine),
            &changes.postponed,
        )
        .await?;
        finish::insert(connection, sql::RESULTS.text(engine), &changes.results).await?;
        upsert_campaign_counts(connection, engine, &changes.campaign_counts).await?;

        let at = now();
        let deliveries = self.results.deliveries_of(&complete);
        let Completed {
            history,
            events,
            campaigns: mut closed_campaigns,
            ..
        } = finish::complete(connection, engine, &self.builder, complete, &deliveries, at).await?;
        closed_campaigns.extend(&changes.closed_campaigns);
        let history = Rows::join([&changes.history, &history].into_iter());
        finish::insert(connection, sql::HISTORY.text(engine), &history).await?;

        // Without a row that has the lease, nothing tells that it is still valid.
        let has_lease = !(changes.closed.is_empty()
            && changes.messages.is_empty()
            && changes.ended_waits.is_empty());
        let lease = (self.results.keeps_events && has_lease).then_some(node);
        let mut events = batches(events, at);
        events.splice(0..0, changes.events.iter().cloned());
        insert_events(connection, engine, &events, lease, at).await?;
        let batch = events.first().map(|batch| batch.id);
        let recorded = Recorded {
            lost: lost.iter().copied().collect(),
            events: lease.map_or_else(Vec::new, |_| events),
        };
        *self.last() = Last {
            recorded: recorded.clone(),
            campaigns: closed_campaigns.clone(),
            campaign_probe: changes.campaign_probe.clone(),
            batch,
        };
        Ok((
            recorded,
            closed_campaigns,
            changes.results.count()
                + changes.new_waits.count()
                + changes.postponed.count()
                + changes.campaign_counts.len(),
        ))
    }
}
