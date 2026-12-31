//! Delivery and open tracking persistence (Phase 4A).
//!
//! Reports are group-committed in batches of up to [`MAX_ROWS`] (1,000) events per transaction so
//! 1,000 reports execute a fixed O(1) number of SQL statements:
//! - Message reports load deliveries for the batch's `message_id`s, match the 7-byte
//!   `(user_id, device_id)` hash in Rust, and update `delivered_at` / `opened_at` with `COALESCE`
//!   so the first timestamp stays on repeats.
//! - Reports that arrive before the server finishes writing the `deliveries` row for an open
//!   message are held briefly in a bounded [`PendingTracking`] buffer and applied as soon as
//!   [`Store::record`] writes the delivery row (with a short one-shot retry for multi-node
//!   PostgreSQL deployments).
//! - Campaign reports set bits in `campaign_tracking (campaign_id, part, batch, delivered, opened)`
//!   and are counted by popcount on demand; absent or empty bitsets stay `None` (unknown, never
//!   `0`).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use sqlx::{AnyConnection, Row};
use tokio::{sync::oneshot, time::sleep};

use super::{
    Queue, Store, StoreError,
    engine::Engine,
    events::insert_events,
    row,
    rows::{MAX_ROWS, Rows},
    sql::Sql,
    writer::{Write, Writer, crashed},
};
use crate::{
    locks::lock,
    model::{AppName, CampaignId, MessageId, Millis, now},
    telemetry::CommitKind,
    tracking::{Target, TrackingEventKind, device_hash},
    webhooks::{Event, EventBuilder, OpenedEvent, batches},
};

/// Maximum queued tracking events waiting for a writer turn before returning `503`.
const QUEUE_CAPACITY: usize = 16_384;

/// Maximum early tracking reports held in memory awaiting their `deliveries` row.
const MAX_PENDING_EARLY: usize = 4_096;

/// How long an early tracking report stays in memory before expiring.
const PENDING_TTL: Duration = Duration::from_secs(60);

/// One verified tracking event ready to persist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackingReport {
    pub app: AppName,
    pub target: Target,
    pub kind: TrackingEventKind,
    pub at: Millis,
}

/// `$1`: `[message_id_hex, ...]`. Locks matched rows on PostgreSQL in primary-key order so two
/// concurrent `opened` reports cannot both observe `opened_at IS NULL` and emit duplicate
/// `message.opened` webhooks.
pub(super) const FIND_DELIVERIES: Sql = Sql {
    sqlite: "
        SELECT lower(hex(message_id)), user_id, device_id, delivered_at, opened_at
        FROM deliveries
        WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1))
        ORDER BY message_id, user_id, device_id",
    postgres: "
        SELECT encode(message_id, 'hex'), user_id, device_id, delivered_at, opened_at
        FROM deliveries
        WHERE message_id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
        ORDER BY message_id, user_id, device_id
        FOR UPDATE",
};

/// `$1`: `[[message_id_hex, user_id, device_id, delivered_at_or_null, opened_at_or_null], ...]`.
/// `COALESCE` ensures the first recorded timestamp always wins.
pub(super) const UPDATE_DELIVERIES: Sql = Sql {
    sqlite: "
        UPDATE deliveries
        SET delivered_at = COALESCE(delivered_at, r.value->>3),
            opened_at = COALESCE(opened_at, r.value->>4)
        FROM jsonb_each($1) r
        WHERE deliveries.message_id = unhex(r.value->>0)
            AND deliveries.user_id = r.value->>1
            AND deliveries.device_id = r.value->>2",
    postgres: "
        UPDATE deliveries
        SET delivered_at = COALESCE(delivered_at, (r.v->>3)::bigint),
            opened_at = COALESCE(opened_at, (r.v->>4)::bigint)
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE deliveries.message_id = ANY(ARRAY[decode(r.v->>0, 'hex')])
            AND deliveries.user_id = r.v->>1
            AND deliveries.device_id = r.v->>2",
};

/// `$1`: `[message_id_hex, ...]`. Checks whether unmatched message IDs are still in flight.
pub(super) const FIND_OPEN_MESSAGES: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)) FROM open_messages
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        SELECT encode(id, 'hex') FROM open_messages
        WHERE id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))",
};

/// `$1`: `[[campaign_id_hex, part, batch], ...]`. Ensures every touched batch row exists before
/// locking it, preventing lost-update races on first insert across PostgreSQL nodes.
pub(super) const ENSURE_CAMPAIGN_TRACKING: Sql = Sql {
    sqlite: "
        INSERT INTO campaign_tracking (campaign_id, part, batch)
        SELECT unhex(value->>0), value->>1, value->>2
        FROM jsonb_each($1) WHERE true
        ON CONFLICT (campaign_id, part, batch) DO NOTHING",
    postgres: "
        INSERT INTO campaign_tracking (campaign_id, part, batch)
        SELECT decode(v->>0, 'hex'), (v->>1)::int, (v->>2)::int
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT (campaign_id, part, batch) DO NOTHING",
};

/// `$1`: `[[campaign_id_hex, part, batch], ...]` sorted by primary key.
pub(super) const LOCK_CAMPAIGN_TRACKING: Sql = Sql {
    sqlite: "
        SELECT lower(hex(t.campaign_id)), t.part, t.batch,
            lower(hex(t.delivered)), lower(hex(t.opened))
        FROM jsonb_each($1) r
        CROSS JOIN campaign_tracking t
            ON t.campaign_id = unhex(r.value->>0)
            AND t.part = r.value->>1
            AND t.batch = r.value->>2",
    postgres: "
        SELECT encode(t.campaign_id, 'hex'), t.part, t.batch,
            encode(t.delivered, 'hex'), encode(t.opened, 'hex')
        FROM jsonb_array_elements($1::jsonb) r(v)
        JOIN campaign_tracking t
            ON t.campaign_id = ANY(ARRAY[decode(r.v->>0, 'hex')])
            AND t.part = (r.v->>1)::int
            AND t.batch = (r.v->>2)::int
        ORDER BY t.campaign_id, t.part, t.batch
        FOR UPDATE OF t",
};

/// `$1`: `[[campaign_id_hex, part, batch, delivered_hex_or_null, opened_hex_or_null], ...]`.
pub(super) const UPDATE_CAMPAIGN_TRACKING: Sql = Sql {
    sqlite: "
        UPDATE campaign_tracking
        SET delivered = unhex(r.value->>3),
            opened = unhex(r.value->>4)
        FROM jsonb_each($1) r
        WHERE campaign_tracking.campaign_id = unhex(r.value->>0)
            AND campaign_tracking.part = r.value->>1
            AND campaign_tracking.batch = r.value->>2",
    postgres: "
        UPDATE campaign_tracking
        SET delivered = decode(r.v->>3, 'hex'),
            opened = decode(r.v->>4, 'hex')
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE campaign_tracking.campaign_id = ANY(ARRAY[decode(r.v->>0, 'hex')])
            AND campaign_tracking.part = (r.v->>1)::int
            AND campaign_tracking.batch = (r.v->>2)::int",
};

/// `$1`: `[campaign_id_hex, ...]`. Reads bitsets for campaign counts only when tracking is on.
pub(super) const READ_CAMPAIGN_TRACKING: Sql = Sql {
    sqlite: "
        SELECT lower(hex(campaign_id)), lower(hex(delivered)), lower(hex(opened))
        FROM campaign_tracking
        WHERE campaign_id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        SELECT encode(campaign_id, 'hex'), encode(delivered, 'hex'), encode(opened, 'hex')
        FROM campaign_tracking
        WHERE campaign_id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))",
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, FIND_DELIVERIES),
    (super::sql::PlanKind::Batch, UPDATE_DELIVERIES),
    (super::sql::PlanKind::Batch, FIND_OPEN_MESSAGES),
    (super::sql::PlanKind::Batch, ENSURE_CAMPAIGN_TRACKING),
    (super::sql::PlanKind::Batch, LOCK_CAMPAIGN_TRACKING),
    (super::sql::PlanKind::Batch, UPDATE_CAMPAIGN_TRACKING),
    (super::sql::PlanKind::Reader, READ_CAMPAIGN_TRACKING),
];

/// What one committed tracking batch needs after the transaction finishes.
#[derive(Default)]
struct BatchOutcome {
    /// Newly opened `(message_id, user_id)` pairs to notify `fallback::answered`.
    opened_users: Vec<(MessageId, Box<str>)>,
    /// Unmatched reports whose message is still in `open_messages`.
    early_reports: Vec<TrackingReport>,
    /// Number of SQL statements executed in the transaction (used by tests).
    #[cfg_attr(not(test), allow(dead_code))]
    statements: usize,
}

/// Group-commits concurrent tracking reports into one transaction of up to [`MAX_ROWS`] events,
/// using the existing [`Writer`] with zero background tasks.
pub(super) struct TrackingBatcher {
    engine: Engine,
    events: EventBuilder,
    waiting: Mutex<TrackingWaiting>,
}

#[derive(Default)]
struct TrackingWaiting {
    calls: VecDeque<TrackCall>,
    total_events: usize,
    has_group: bool,
}

/// Newly opened `(message_id, user_id)` pairs returned by a committed tracking batch.
type OpenedUsers = Vec<(MessageId, Box<str>)>;

/// `(campaign_id, part, batch)` key for `campaign_tracking`.
type CampaignBatchKey = (CampaignId, u16, u32);

/// Existing `(delivered, opened)` bitset blobs for one `campaign_tracking` row.
type CampaignBitsets = (Option<Vec<u8>>, Option<Vec<u8>>);

struct TrackCall {
    reports: Vec<TrackingReport>,
    reply: oneshot::Sender<Result<OpenedUsers, StoreError>>,
}

impl TrackingBatcher {
    pub(super) fn new(engine: Engine, events: EventBuilder) -> Self {
        Self {
            engine,
            events,
            waiting: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, TrackingWaiting> {
        lock(&self.waiting)
    }

    fn push(
        self: &Arc<Self>,
        writer: &Writer,
        pending: &Arc<PendingTracking>,
        call: TrackCall,
    ) -> Result<(), StoreError> {
        let mut waiting = self.lock();
        let count = call.reports.len();
        if !waiting.calls.is_empty() && waiting.total_events + count > QUEUE_CAPACITY {
            return Err(StoreError::Busy);
        }
        waiting.total_events += count;
        waiting.calls.push_back(call);
        let needs_group = !std::mem::replace(&mut waiting.has_group, true);
        drop(waiting);
        if needs_group {
            self.push_group(writer, pending);
        }
        Ok(())
    }

    fn push_group(self: &Arc<Self>, writer: &Writer, pending: &Arc<PendingTracking>) {
        let group = TrackGroup {
            batcher: Arc::clone(self),
            writer: writer.clone(),
            pending: Arc::clone(pending),
            calls: None,
            outcome: BatchOutcome::default(),
        };
        writer.push(Queue::Other, Box::new(group));
    }

    fn take(self: &Arc<Self>, writer: &Writer, pending: &Arc<PendingTracking>) -> Vec<TrackCall> {
        let mut calls = Vec::new();
        let mut count = 0;
        let mut waiting = self.lock();
        while let Some(front) = waiting.calls.front() {
            let next_len = front.reports.len();
            if !calls.is_empty() && count + next_len > MAX_ROWS {
                break;
            }
            let call = waiting.calls.pop_front().expect("front exists");
            waiting.total_events -= next_len;
            count += next_len;
            calls.push(call);
        }
        waiting.has_group = !waiting.calls.is_empty();
        let has_more = waiting.has_group;
        drop(waiting);
        if has_more {
            self.push_group(writer, pending);
        }
        calls
    }
}

struct TrackGroup {
    batcher: Arc<TrackingBatcher>,
    writer: Writer,
    pending: Arc<PendingTracking>,
    calls: Option<Vec<TrackCall>>,
    outcome: BatchOutcome,
}

impl TrackGroup {
    fn calls(&mut self) -> &mut Vec<TrackCall> {
        let take = || self.batcher.take(&self.writer, &self.pending);
        self.calls.get_or_insert_with(take)
    }
}

impl Write for TrackGroup {
    fn kind(&self) -> CommitKind {
        CommitKind::Other
    }

    fn apply<'a>(
        &'a mut self,
        connection: &'a mut AnyConnection,
    ) -> BoxFuture<'a, sqlx::Result<()>> {
        let engine = self.batcher.engine;
        let events = self.batcher.events.clone();
        let calls = self.calls();
        let reports: Vec<TrackingReport> = calls
            .iter()
            .flat_map(|call| call.reports.iter().cloned())
            .collect();
        let outcome_slot = &mut self.outcome;
        Box::pin(async move {
            *outcome_slot = apply_batch(connection, engine, &events, &reports).await?;
            Ok(())
        })
    }

    fn rows(&self) -> usize {
        self.calls
            .iter()
            .flatten()
            .map(|call| call.reports.len())
            .sum()
    }

    fn finish(mut self: Box<Self>, result: Result<(), StoreError>) {
        let calls = std::mem::take(self.calls());
        let outcome = std::mem::take(&mut self.outcome);
        if result.is_ok() && !outcome.early_reports.is_empty() {
            self.pending.insert_early(outcome.early_reports);
        }
        let mut opened = outcome.opened_users;
        for call in calls {
            let reply = match &result {
                Ok(()) => Ok(std::mem::take(&mut opened)),
                Err(error) => Err(error.clone()),
            };
            if let Err(Ok(returned)) = call.reply.send(reply) {
                // Caller disconnected; hand `opened` to the next live caller in this batch.
                opened = returned;
            }
        }
    }
}

/// Bounded in-memory buffer for tracking reports that arrived before the node finished writing
/// the `deliveries` row. Zero cost on the hot path when empty (`has_any` atomic check).
#[derive(Default)]
pub(super) struct PendingTracking {
    has_any: AtomicBool,
    inner: Mutex<PendingInner>,
}

#[derive(Default)]
struct PendingInner {
    by_message: HashMap<MessageId, Vec<PendingEntry>>,
    total: usize,
}

struct PendingEntry {
    app: AppName,
    device_hash: [u8; 7],
    delivered_at: Option<Millis>,
    opened_at: Option<Millis>,
    stored_at: Instant,
}

impl PendingTracking {
    pub(super) fn has_any(&self) -> bool {
        self.has_any.load(Ordering::Relaxed)
    }

    /// Inserts unmatched early reports, merging repeats to preserve the first timestamp.
    /// Returns the distinct message IDs inserted.
    fn insert_early(&self, reports: Vec<TrackingReport>) -> Vec<MessageId> {
        if reports.is_empty() {
            return Vec::new();
        }
        let now_inst = Instant::now();
        let mut inner = lock(&self.inner);
        prune_expired(&mut inner, now_inst);
        let mut touched = BTreeSet::new();
        for report in reports {
            let Target::Message { id, device_hash } = report.target else {
                continue;
            };
            touched.insert(id);
            let entries = inner.by_message.entry(id).or_default();
            if let Some(existing) = entries.iter_mut().find(|e| e.device_hash == device_hash) {
                match report.kind {
                    TrackingEventKind::Delivered => {
                        existing.delivered_at.get_or_insert(report.at);
                    }
                    TrackingEventKind::Opened => {
                        existing.opened_at.get_or_insert(report.at);
                    }
                }
                existing.stored_at = now_inst;
            } else {
                if inner.total >= MAX_PENDING_EARLY {
                    // Evict an oldest entry to stay strictly bounded in memory.
                    evict_oldest(&mut inner);
                }
                let entries = inner.by_message.entry(id).or_default();
                entries.push(PendingEntry {
                    app: report.app,
                    device_hash,
                    delivered_at: (report.kind == TrackingEventKind::Delivered)
                        .then_some(report.at),
                    opened_at: (report.kind == TrackingEventKind::Opened).then_some(report.at),
                    stored_at: now_inst,
                });
                inner.total += 1;
            }
        }
        self.has_any.store(inner.total > 0, Ordering::Relaxed);
        touched.into_iter().collect()
    }

    /// Pops all pending early reports for `message_ids`.
    fn take_for(&self, message_ids: &[MessageId]) -> Vec<TrackingReport> {
        if !self.has_any() || message_ids.is_empty() {
            return Vec::new();
        }
        let now_inst = Instant::now();
        let mut inner = lock(&self.inner);
        prune_expired(&mut inner, now_inst);
        let mut out = Vec::new();
        for &id in message_ids {
            if let Some(entries) = inner.by_message.remove(&id) {
                inner.total = inner.total.saturating_sub(entries.len());
                for entry in entries {
                    if let Some(at) = entry.delivered_at {
                        out.push(TrackingReport {
                            app: entry.app.clone(),
                            target: Target::Message {
                                id,
                                device_hash: entry.device_hash,
                            },
                            kind: TrackingEventKind::Delivered,
                            at,
                        });
                    }
                    if let Some(at) = entry.opened_at {
                        out.push(TrackingReport {
                            app: entry.app,
                            target: Target::Message {
                                id,
                                device_hash: entry.device_hash,
                            },
                            kind: TrackingEventKind::Opened,
                            at,
                        });
                    }
                }
            }
        }
        self.has_any.store(inner.total > 0, Ordering::Relaxed);
        out
    }

    fn contains_any(&self, message_ids: &[MessageId]) -> bool {
        if !self.has_any() {
            return false;
        }
        let inner = lock(&self.inner);
        message_ids
            .iter()
            .any(|id| inner.by_message.contains_key(id))
    }
}

fn prune_expired(inner: &mut PendingInner, now_inst: Instant) {
    let mut removed = 0usize;
    inner.by_message.retain(|_, entries| {
        let before = entries.len();
        entries.retain(|entry| now_inst.saturating_duration_since(entry.stored_at) < PENDING_TTL);
        removed += before - entries.len();
        !entries.is_empty()
    });
    inner.total = inner.total.saturating_sub(removed);
}

fn evict_oldest(inner: &mut PendingInner) {
    let oldest = inner
        .by_message
        .iter()
        .filter_map(|(&id, entries)| entries.iter().map(|e| e.stored_at).min().map(|at| (id, at)))
        .min_by_key(|(_, at)| *at)
        .map(|(id, _)| id);
    if let Some(id) = oldest
        && let Some(entries) = inner.by_message.remove(&id)
    {
        inner.total = inner.total.saturating_sub(entries.len());
    }
}

struct MessageReportAgg {
    app: AppName,
    delivered_at: Option<Millis>,
    opened_at: Option<Millis>,
}

#[derive(Default)]
struct CampaignBitUpdates {
    delivered: Vec<u16>,
    opened: Vec<u16>,
}

/// Applies a batch of up to [`MAX_ROWS`] tracking reports in one transaction with a fixed O(1)
/// number of SQL statements.
async fn apply_batch(
    connection: &mut AnyConnection,
    engine: Engine,
    events: &EventBuilder,
    reports: &[TrackingReport],
) -> sqlx::Result<BatchOutcome> {
    let mut outcome = BatchOutcome::default();
    if reports.is_empty() {
        return Ok(outcome);
    }

    let mut message_map: BTreeMap<(MessageId, [u8; 7]), MessageReportAgg> = BTreeMap::new();
    let mut campaign_map: BTreeMap<(CampaignId, u16, u32), CampaignBitUpdates> = BTreeMap::new();

    for report in reports {
        match report.target {
            Target::Message { id, device_hash } => {
                let entry =
                    message_map
                        .entry((id, device_hash))
                        .or_insert_with(|| MessageReportAgg {
                            app: report.app.clone(),
                            delivered_at: None,
                            opened_at: None,
                        });
                // Preserve the first timestamp on repeats within the same batch.
                match report.kind {
                    TrackingEventKind::Delivered => {
                        entry.delivered_at.get_or_insert(report.at);
                    }
                    TrackingEventKind::Opened => {
                        entry.opened_at.get_or_insert(report.at);
                    }
                }
            }
            Target::Campaign {
                id,
                part,
                batch,
                position,
            } => {
                let entry = campaign_map.entry((id, part, batch)).or_default();
                match report.kind {
                    TrackingEventKind::Delivered => entry.delivered.push(position),
                    TrackingEventKind::Opened => entry.opened.push(position),
                }
            }
        }
    }

    // 1. Message reports.
    if !message_map.is_empty() {
        let message_ids: BTreeSet<MessageId> = message_map.keys().map(|(id, _)| *id).collect();
        let id_rows = Rows::of(message_ids.iter().map(|id| id.hex()));
        let rows = sqlx::query(FIND_DELIVERIES.text(engine))
            .bind(id_rows.text())
            .fetch_all(&mut *connection)
            .await?;
        outcome.statements += 1;

        let mut matched: BTreeSet<(MessageId, [u8; 7])> = BTreeSet::new();
        let mut updates = Rows::default();
        let mut emitted: Vec<Event> = Vec::new();
        let mut opened_users: BTreeSet<(MessageId, Box<str>)> = BTreeSet::new();

        for item in &rows {
            let id = row::message_id(item, 0)?;
            let user_id = row::text(item, 1)?;
            let device_id = row::text(item, 2)?;
            let existing_delivered: Option<Millis> = item.try_get(3)?;
            let existing_opened: Option<Millis> = item.try_get(4)?;
            let hash = device_hash(&user_id, &device_id);

            let Some(agg) = message_map.get(&(id, hash)) else {
                continue;
            };
            matched.insert((id, hash));

            let new_delivered = existing_delivered
                .is_none()
                .then_some(agg.delivered_at)
                .flatten();
            let new_opened = existing_opened.is_none().then_some(agg.opened_at).flatten();
            if new_delivered.is_some() || new_opened.is_some() {
                updates.push(&(id.hex(), &user_id, &device_id, new_delivered, new_opened));
            }
            if let Some(opened_at) = new_opened {
                if let Some(event) = events.message_opened(&OpenedEvent {
                    app: &agg.app,
                    id,
                    user: &user_id,
                    device: &device_id,
                    at: opened_at,
                }) {
                    emitted.push(event);
                }
                opened_users.insert((id, user_id));
            }
        }

        if !updates.is_empty() {
            sqlx::query(UPDATE_DELIVERIES.text(engine))
                .bind(updates.text())
                .execute(&mut *connection)
                .await?;
            outcome.statements += 1;
        }

        if !emitted.is_empty() {
            let at = now();
            let event_batches = batches(emitted, at);
            insert_events(connection, engine, &event_batches, None, at).await?;
            outcome.statements += 1;
        }

        outcome.opened_users = opened_users.into_iter().collect();

        // Check if any unmatched reports belong to messages still in `open_messages`.
        let unmatched_ids: BTreeSet<MessageId> = message_map
            .keys()
            .filter(|key| !matched.contains(key))
            .map(|(id, _)| *id)
            .collect();
        if !unmatched_ids.is_empty() {
            let open_rows = Rows::of(unmatched_ids.iter().map(|id| id.hex()));
            let found = sqlx::query(FIND_OPEN_MESSAGES.text(engine))
                .bind(open_rows.text())
                .fetch_all(&mut *connection)
                .await?;
            outcome.statements += 1;

            let open_set: BTreeSet<MessageId> = found
                .iter()
                .map(|r| row::message_id(r, 0))
                .collect::<sqlx::Result<_>>()?;

            for (&(id, hash), agg) in &message_map {
                if matched.contains(&(id, hash)) || !open_set.contains(&id) {
                    continue;
                }
                if let Some(at) = agg.delivered_at {
                    outcome.early_reports.push(TrackingReport {
                        app: agg.app.clone(),
                        target: Target::Message {
                            id,
                            device_hash: hash,
                        },
                        kind: TrackingEventKind::Delivered,
                        at,
                    });
                }
                if let Some(at) = agg.opened_at {
                    outcome.early_reports.push(TrackingReport {
                        app: agg.app.clone(),
                        target: Target::Message {
                            id,
                            device_hash: hash,
                        },
                        kind: TrackingEventKind::Opened,
                        at,
                    });
                }
            }
        }
    }

    // 2. Campaign reports (bitset OR per `(campaign_id, part, batch)`).
    if !campaign_map.is_empty() {
        let key_rows = Rows::of(
            campaign_map
                .keys()
                .map(|(cid, part, batch)| (cid.hex(), i64::from(*part), i64::from(*batch))),
        );
        sqlx::query(ENSURE_CAMPAIGN_TRACKING.text(engine))
            .bind(key_rows.text())
            .execute(&mut *connection)
            .await?;
        outcome.statements += 1;

        let locked = sqlx::query(LOCK_CAMPAIGN_TRACKING.text(engine))
            .bind(key_rows.text())
            .fetch_all(&mut *connection)
            .await?;
        outcome.statements += 1;

        let mut existing_bits: BTreeMap<CampaignBatchKey, CampaignBitsets> = BTreeMap::new();
        for item in &locked {
            let cid = CampaignId::from_hex(item.try_get(0)?).map_err(row::wrong(0))?;
            let part: u16 = row::number(item, 1)?;
            let batch: u32 = row::number(item, 2)?;
            let delivered = decode_optional_hex(item.try_get(3)?, 3)?;
            let opened = decode_optional_hex(item.try_get(4)?, 4)?;
            existing_bits.insert((cid, part, batch), (delivered, opened));
        }

        let mut bit_updates = Rows::default();
        for (&key, changes) in &campaign_map {
            let (mut delivered, mut opened) = existing_bits.remove(&key).unwrap_or((None, None));
            let changed_d = set_bits(&mut delivered, &changes.delivered);
            let changed_o = set_bits(&mut opened, &changes.opened);
            if changed_d || changed_o {
                let delivered_hex = delivered.as_deref().map(hex::encode);
                let opened_hex = opened.as_deref().map(hex::encode);
                bit_updates.push(&(
                    key.0.hex(),
                    i64::from(key.1),
                    i64::from(key.2),
                    delivered_hex,
                    opened_hex,
                ));
            }
        }

        if !bit_updates.is_empty() {
            sqlx::query(UPDATE_CAMPAIGN_TRACKING.text(engine))
                .bind(bit_updates.text())
                .execute(&mut *connection)
                .await?;
            outcome.statements += 1;
        }
    }

    Ok(outcome)
}

fn decode_optional_hex(text: Option<&str>, column: usize) -> sqlx::Result<Option<Vec<u8>>> {
    let Some(text) = text.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    hex::decode(text).map(Some).map_err(row::wrong(column))
}

/// Sets each bit position in `bitset`, growing it as needed. Returns `true` if any bit flipped
/// from 0 to 1.
fn set_bits(bitset: &mut Option<Vec<u8>>, positions: &[u16]) -> bool {
    if positions.is_empty() {
        return false;
    }
    let max_pos = positions.iter().copied().max().unwrap_or(0) as usize;
    let needed_len = (max_pos / 8) + 1;
    let bytes = bitset.get_or_insert_with(|| vec![0u8; needed_len]);
    if bytes.len() < needed_len {
        bytes.resize(needed_len, 0);
    }
    let mut changed = false;
    for &pos in positions {
        let byte_idx = (pos as usize) / 8;
        let mask = 1u8 << ((pos as usize) % 8);
        if bytes[byte_idx] & mask == 0 {
            bytes[byte_idx] |= mask;
            changed = true;
        }
    }
    changed
}

/// Counts 1-bits in a lowercase/uppercase hex string without allocating.
fn hex_popcount(hex: &str) -> u64 {
    hex.bytes()
        .filter_map(|byte| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        })
        .map(|nibble| u64::from(nibble.count_ones()))
        .sum()
}

impl Store {
    /// Records verified delivery and open tracking events in batches (group-committed across
    /// concurrent requests via `Queue::Other`).
    pub async fn record_tracking(&self, reports: Vec<TrackingReport>) -> Result<(), StoreError> {
        if reports.is_empty() {
            return Ok(());
        }
        let message_ids: Vec<MessageId> = reports
            .iter()
            .filter_map(|r| match r.target {
                Target::Message { id, .. } => Some(id),
                Target::Campaign { .. } => None,
            })
            .collect();

        self.record_tracking_batch(reports).await?;

        // If any report landed in `pending_tracking` because its delivery row has not been
        // written yet (e.g. another PostgreSQL node is recording it), schedule a lightweight
        // one-shot retry. Zero tasks are spawned on normal reports or when tracking is off.
        if self.pending_tracking.contains_any(&message_ids) {
            let store = self.clone();
            tokio::spawn(async move {
                for delay in [Duration::from_millis(100), Duration::from_millis(400)] {
                    sleep(delay).await;
                    let pending = store.pending_tracking.take_for(&message_ids);
                    if pending.is_empty() {
                        break;
                    }
                    let _ = store.record_tracking_batch(pending).await;
                }
            });
        }

        Ok(())
    }

    async fn record_tracking_batch(&self, reports: Vec<TrackingReport>) -> Result<(), StoreError> {
        if reports.is_empty() {
            return Ok(());
        }

        let mut remaining = reports;
        let mut all_opened = Vec::new();
        while !remaining.is_empty() {
            let split_at = remaining.len().min(MAX_ROWS);
            let rest = remaining.split_off(split_at);
            let chunk = std::mem::replace(&mut remaining, rest);
            let (reply, result) = oneshot::channel();
            self.tracking.push(
                &self.writer,
                &self.pending_tracking,
                TrackCall {
                    reports: chunk,
                    reply,
                },
            )?;
            let opened = result.await.map_err(|_| crashed())??;
            all_opened.extend(opened);
        }

        for (message_id, user_id) in all_opened {
            let _ = super::fallback::answered(self, message_id, &user_id).await;
        }

        Ok(())
    }

    /// Flushes any early tracking reports that arrived before [`Store::record`] inserted rows
    /// into `deliveries`. Fast-paths with a single relaxed atomic load when no early reports exist.
    pub(super) async fn flush_pending_tracking(&self, message_ids: &[MessageId]) {
        if !self.pending_tracking.has_any() || message_ids.is_empty() {
            return;
        }
        let pending = self.pending_tracking.take_for(message_ids);
        if !pending.is_empty() {
            let _ = self.record_tracking_batch(pending).await;
        }
    }

    /// Reads `(delivered, opened)` tracking counts for campaigns by summing bitset popcounts.
    /// Absent or empty bitsets return `None` (unknown, never `0`). Callers invoke this ONLY when
    /// `Feature::Tracking` is enabled for the app.
    pub async fn campaign_tracking(
        &self,
        ids: &[CampaignId],
    ) -> Result<BTreeMap<CampaignId, (Option<u64>, Option<u64>)>, StoreError> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let id_rows = Rows::of(ids.iter().map(|id| id.hex()));
        let query = sqlx::query(self.text(READ_CAMPAIGN_TRACKING)).bind(id_rows.text().to_owned());
        let rows = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;

        let mut totals: BTreeMap<CampaignId, (u64, u64)> = BTreeMap::new();
        for item in &rows {
            let cid = CampaignId::from_hex(item.try_get(0)?).map_err(row::wrong(0))?;
            let delivered_hex: Option<&str> = item.try_get(1)?;
            let opened_hex: Option<&str> = item.try_get(2)?;
            let entry = totals.entry(cid).or_default();
            if let Some(hex) = delivered_hex.filter(|s| !s.is_empty()) {
                entry.0 += hex_popcount(hex);
            }
            if let Some(hex) = opened_hex.filter(|s| !s.is_empty()) {
                entry.1 += hex_popcount(hex);
            }
        }
        Ok(totals
            .into_iter()
            .map(|(cid, (d, o))| (cid, (d > 0).then_some(d), (o > 0).then_some(o)))
            .map(|(cid, d, o)| (cid, (d, o)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use sqlx::{Connection, Row};

    use super::*;
    use crate::{
        config::Config,
        message::Message,
        model::Status,
        store::{Finished, NewMessage, Page, Results, StoreOptions, testing::TestDatabase},
        story::DeliveryEnd,
        telemetry::Metrics,
        testing::{APP, ended, message, user},
        webhooks::EventFilter,
    };

    async fn open_with_events(database: &TestDatabase, events: &[&str]) -> Store {
        let mut config = Config::for_tests("/unused".as_ref());
        if !events.is_empty() {
            config.webhooks[0].events = EventFilter::parse(events.iter().copied()).unwrap();
        }
        let options = StoreOptions {
            lease_duration: Duration::from_secs(30),
            events: EventBuilder::new(&config.apps, &config.webhooks),
            metrics: Metrics::default(),
        };
        database.open_with(options).await.unwrap()
    }

    async fn store_delivered_message(store: &Store, users: &[(&str, &str)]) -> Arc<Message> {
        let msg = Arc::new(message(users.iter().map(|(u, _)| user(u))));
        store
            .accept_now(
                vec![NewMessage {
                    message: Arc::clone(&msg),
                    waits_for: None,
                }],
                None,
            )
            .await
            .unwrap();
        let deliveries = users
            .iter()
            .map(|(u, d)| ended(u, d, Status::Accepted, None))
            .collect();
        store
            .record_now(Results {
                finished: vec![Finished {
                    message: Arc::clone(&msg),
                    finished_at: msg.id.created_at() + 20,
                    deliveries,
                }],
                ..Results::default()
            })
            .await
            .unwrap();
        msg
    }

    async fn webhook_events(database: &TestDatabase, kind: &str) -> Vec<serde_json::Value> {
        let mut conn = database.connect().await;
        let rows = sqlx::query("SELECT body FROM event_batches ORDER BY id")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        rows.iter()
            .flat_map(|r| {
                let body: serde_json::Value = serde_json::from_str(r.get(0)).unwrap();
                body["data"]["events"].as_array().unwrap().clone()
            })
            .filter(|ev| ev["type"] == kind)
            .collect()
    }

    #[tokio::test]
    async fn preserves_first_timestamp_and_emits_opened_webhook_only_once_when_subscribed() {
        let database = TestDatabase::new();
        let store = open_with_events(&database, &["message.opened"]).await;
        let msg = store_delivered_message(&store, &[("ann", "phone")]).await;
        let target = Target::Message {
            id: msg.id,
            device_hash: device_hash("ann", "phone"),
        };
        let t1 = msg.id.created_at() + 1_000;
        let t2 = msg.id.created_at() + 2_000;
        let t3 = msg.id.created_at() + 3_000;
        let t4 = msg.id.created_at() + 4_000;

        store
            .record_tracking(vec![
                TrackingReport {
                    app: APP.into(),
                    target,
                    kind: TrackingEventKind::Delivered,
                    at: t1,
                },
                TrackingReport {
                    app: APP.into(),
                    target,
                    kind: TrackingEventKind::Delivered,
                    at: t2,
                },
            ])
            .await
            .unwrap();
        // Repeat in a subsequent transaction must still keep `t1`.
        store
            .record_tracking(vec![
                TrackingReport {
                    app: APP.into(),
                    target,
                    kind: TrackingEventKind::Delivered,
                    at: t3,
                },
                TrackingReport {
                    app: APP.into(),
                    target,
                    kind: TrackingEventKind::Opened,
                    at: t3,
                },
            ])
            .await
            .unwrap();
        // Repeat `opened` must keep `t3` and must NOT emit a second webhook.
        store
            .record_tracking(vec![TrackingReport {
                app: APP.into(),
                target,
                kind: TrackingEventKind::Opened,
                at: t4,
            }])
            .await
            .unwrap();

        let record = store
            .message(
                &APP.into(),
                msg.id,
                Page {
                    limit: 10,
                    after: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.deliveries.len(), 1);
        let d = &record.deliveries[0];
        assert_eq!(d.delivered_at, Some(t1));
        assert_eq!(d.opened_at, Some(t3));
        let end = DeliveryEnd {
            status: d.status,
            reason: d.reason.clone(),
            finished_at: d.finished_at.unwrap(),
            took: d.took,
            tries: d.tries,
            delivered_at: d.delivered_at,
            opened_at: d.opened_at,
            read_at: d.read_at,
        };
        let steps = d.story.of_delivery(&end);
        let step_names: Vec<_> = steps
            .iter()
            .map(|e| {
                serde_json::to_value(e).unwrap()["step"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert!(step_names.ends_with(&["delivered".to_owned(), "opened".to_owned()]));

        let opened_events = webhook_events(&database, "message.opened").await;
        assert_eq!(opened_events.len(), 1);
        assert_eq!(opened_events[0]["data"]["id"], msg.id.to_string());
        assert_eq!(opened_events[0]["data"]["user"], "ann");
        assert_eq!(opened_events[0]["data"]["device"], "phone");

        // Default webhook filter must NOT emit `message.opened`.
        let db_default = TestDatabase::new();
        let store_default = db_default.open().await;
        let msg2 = store_delivered_message(&store_default, &[("bob", "phone")]).await;
        store_default
            .record_tracking(vec![TrackingReport {
                app: APP.into(),
                target: Target::Message {
                    id: msg2.id,
                    device_hash: device_hash("bob", "phone"),
                },
                kind: TrackingEventKind::Opened,
                at: now(),
            }])
            .await
            .unwrap();
        assert!(
            webhook_events(&db_default, "message.opened")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn applies_report_that_arrives_before_delivery_row_is_stored() {
        let database = TestDatabase::new();
        let store = open_with_events(&database, &["message.opened"]).await;

        // 1. Accept message into `open_messages` (no row in `deliveries` yet).
        let msg = Arc::new(message([user("ann")]));
        store
            .accept_now(
                vec![NewMessage {
                    message: Arc::clone(&msg),
                    waits_for: None,
                }],
                None,
            )
            .await
            .unwrap();

        // 2. Phone reports delivered (twice) and opened BEFORE `record_now` writes `deliveries`.
        let target = Target::Message {
            id: msg.id,
            device_hash: device_hash("ann", "phone"),
        };
        let t1 = msg.id.created_at() + 50;
        let t2 = msg.id.created_at() + 90;
        let t3 = msg.id.created_at() + 120;
        store
            .record_tracking(vec![
                TrackingReport {
                    app: APP.into(),
                    target,
                    kind: TrackingEventKind::Delivered,
                    at: t1,
                },
                TrackingReport {
                    app: APP.into(),
                    target,
                    kind: TrackingEventKind::Delivered,
                    at: t2,
                },
                TrackingReport {
                    app: APP.into(),
                    target,
                    kind: TrackingEventKind::Opened,
                    at: t3,
                },
            ])
            .await
            .unwrap();

        // 3. Server finishes recording the delivery row.
        store
            .record_now(Results {
                finished: vec![Finished {
                    message: Arc::clone(&msg),
                    finished_at: msg.id.created_at() + 60,
                    deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
                }],
                ..Results::default()
            })
            .await
            .unwrap();

        // 4. Early reports must now be reflected on the delivery and in the webhook.
        let record = store
            .message(
                &APP.into(),
                msg.id,
                Page {
                    limit: 10,
                    after: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.deliveries[0].delivered_at, Some(t1));
        assert_eq!(record.deliveries[0].opened_at, Some(t3));
        assert_eq!(webhook_events(&database, "message.opened").await.len(), 1);
    }

    #[tokio::test]
    async fn campaign_bitsets_are_idempotent_and_keep_unknown_as_none() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let cid = CampaignId::new();

        // Unknown before any report arrives (never Some(0)).
        let empty = store.campaign_tracking(&[cid]).await.unwrap();
        assert!(empty.is_empty());

        // Only `opened` reports arrive -> `delivered` MUST stay `None` (unknown, never 0).
        let at = now();
        store
            .record_tracking(vec![
                TrackingReport {
                    app: APP.into(),
                    target: Target::Campaign {
                        id: cid,
                        part: 0,
                        batch: 0,
                        position: 0,
                    },
                    kind: TrackingEventKind::Opened,
                    at,
                },
                TrackingReport {
                    app: APP.into(),
                    target: Target::Campaign {
                        id: cid,
                        part: 0,
                        batch: 0,
                        position: 7,
                    },
                    kind: TrackingEventKind::Opened,
                    at,
                },
                TrackingReport {
                    app: APP.into(),
                    target: Target::Campaign {
                        id: cid,
                        part: 0,
                        batch: 0,
                        position: 7, // duplicate
                    },
                    kind: TrackingEventKind::Opened,
                    at,
                },
                TrackingReport {
                    app: APP.into(),
                    target: Target::Campaign {
                        id: cid,
                        part: 1,
                        batch: 5,
                        position: 999,
                    },
                    kind: TrackingEventKind::Opened,
                    at,
                },
            ])
            .await
            .unwrap();

        let counts = store.campaign_tracking(&[cid]).await.unwrap();
        assert_eq!(counts.get(&cid), Some(&(None, Some(3))));

        // Now add `delivered` reports, including a repeat across transactions.
        for batch_reports in [
            vec![
                TrackingReport {
                    app: APP.into(),
                    target: Target::Campaign {
                        id: cid,
                        part: 0,
                        batch: 0,
                        position: 0,
                    },
                    kind: TrackingEventKind::Delivered,
                    at,
                },
                TrackingReport {
                    app: APP.into(),
                    target: Target::Campaign {
                        id: cid,
                        part: 0,
                        batch: 0,
                        position: 1,
                    },
                    kind: TrackingEventKind::Delivered,
                    at,
                },
            ],
            vec![TrackingReport {
                app: APP.into(),
                target: Target::Campaign {
                    id: cid,
                    part: 0,
                    batch: 0,
                    position: 1, // duplicate in separate tx
                },
                kind: TrackingEventKind::Delivered,
                at,
            }],
        ] {
            store.record_tracking(batch_reports).await.unwrap();
        }

        let counts = store.campaign_tracking(&[cid]).await.unwrap();
        assert_eq!(counts.get(&cid), Some(&(Some(2), Some(3))));
    }

    #[tokio::test]
    async fn records_1000_reports_in_a_fixed_number_of_statements() {
        let database = TestDatabase::new();
        let store = database.open().await;

        let users: Vec<(String, String)> = (0..1_000)
            .map(|i| (format!("u{i:04}"), "phone".to_owned()))
            .collect();
        let refs: Vec<(&str, &str)> = users
            .iter()
            .map(|(u, d)| (u.as_str(), d.as_str()))
            .collect();
        let msg = store_delivered_message(&store, &refs).await;
        let at = now();

        let msg_reports: Vec<TrackingReport> = users
            .iter()
            .map(|(u, d)| TrackingReport {
                app: APP.into(),
                target: Target::Message {
                    id: msg.id,
                    device_hash: device_hash(u, d),
                },
                kind: TrackingEventKind::Delivered,
                at,
            })
            .collect();

        let mut conn = database.connect().await;
        let mut tx = conn.begin().await.unwrap();
        let msg_outcome = apply_batch(&mut tx, store.engine, &store.events, &msg_reports)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // Fixed O(1): 1 SELECT + 1 UPDATE for all 1,000 message reports.
        assert_eq!(msg_outcome.statements, 2);

        let cid = CampaignId::new();
        let cmp_reports: Vec<TrackingReport> = (0..1_000u16)
            .map(|i| TrackingReport {
                app: APP.into(),
                target: Target::Campaign {
                    id: cid,
                    part: 0,
                    batch: u32::from(i / 100),
                    position: i % 100,
                },
                kind: TrackingEventKind::Opened,
                at,
            })
            .collect();

        let mut tx = conn.begin().await.unwrap();
        let cmp_outcome = apply_batch(&mut tx, store.engine, &store.events, &cmp_reports)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // Fixed O(1): 1 ENSURE + 1 LOCK + 1 UPDATE for all 1,000 campaign reports.
        assert_eq!(cmp_outcome.statements, 3);

        let counts = store.campaign_tracking(&[cid]).await.unwrap();
        assert_eq!(counts.get(&cid), Some(&(None, Some(1_000))));
    }
}
