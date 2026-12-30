//! Campaign persistence, feeding, lifecycle transitions, counts and completion detection
//! (Phases 2B, 2D).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use sqlx::{AnyConnection, Row};

use super::{
    Audience, AudienceKey, IdempotencyKey, Queue, Store, StoreError,
    engine::Engine,
    events::insert_events,
    row,
    rows::{Rows, to_json},
    sql::{self, Sql},
};
use crate::{
    audience::Zones,
    campaigns::{Part, compact_positions},
    message::{Content, Message, Options, Positions, Recipient},
    model::{
        AppName, CampaignId, CampaignStatus, Hex, MessageId, Millis, NodeId, ProviderKind,
        ReplaceId, Status, Unknown, Urgency, now,
    },
    reason::{Reason, StoredReason},
    story::{Entry, Step, Story},
    webhooks::{CampaignEventCounts, CampaignStateEvent, EventKind, batches},
};

/// Interval between `campaign.progress` events (10 s).
pub const PROGRESS_INTERVAL_MS: Millis = 10_000;

/// Lookback window when sweeping for running campaigns (365 days scheduling + 28 days max life +
/// buffer).
const RUNNING_SWEEP_WINDOW_MS: Millis = 400 * 24 * 60 * 60 * 1_000;

/// Maximum campaigns checked per app in one periodic sweep.
const RUNNING_SWEEP_LIMIT: i64 = 200;

/// State of one `campaign_parts` row (`0` active, `1` paused, `2` done).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartState {
    Active = 0,
    Paused = 1,
    Done = 2,
}

impl PartState {
    pub const fn number(self) -> i64 {
        self as i64
    }
}

impl TryFrom<i64> for PartState {
    type Error = Unknown;

    fn try_from(value: i64) -> Result<Self, Unknown> {
        match value {
            0 => Ok(Self::Active),
            1 => Ok(Self::Paused),
            2 => Ok(Self::Done),
            _ => Err(Unknown("PartState")),
        }
    }
}

/// Input for [`Store::create_campaign`].
pub struct NewCampaign {
    pub id: CampaignId,
    pub app: AppName,
    pub name: Option<Box<str>>,
    pub audience: Audience,
    pub content: Content,
    pub category: Option<Box<str>>,
    pub urgency: Urgency,
    pub options: Option<Options>,
    pub replace_id: Option<ReplaceId>,
    pub speed: Option<u32>,
    pub lifetime: Millis,
    pub parts: Vec<Part>,
}

/// Result of [`Store::create_campaign`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreatedCampaign {
    Stored,
    Repeated(CampaignId),
    Conflict,
}

/// Result of [`Store::pause_campaign`], [`Store::resume_campaign`], or [`Store::cancel_campaign`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CampaignChange {
    NotFound,
    AlreadyFinished(CampaignStatus),
    Changed(Box<CampaignRecord>),
}

/// Aggregated counts of a campaign.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CampaignCounts {
    pub scanned: u64,
    pub devices: u64,
    pub accepted: u64,
    pub failed: u64,
    pub stopped: u64,
}

impl CampaignCounts {
    pub fn to_event_counts(self) -> CampaignEventCounts {
        CampaignEventCounts {
            scanned: self.scanned,
            devices: self.devices,
            accepted: self.accepted,
            failed: self.failed,
            stopped: self.stopped,
        }
    }
}

/// Stored state of one part of a campaign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CampaignPartRecord {
    pub number: u16,
    pub provider: ProviderKind,
    pub starts_at: Millis,
    pub due_at: Millis,
    pub state: PartState,
    pub reason: Option<StoredReason>,
    pub cursor_user: Option<Box<str>>,
    pub cursor_device: Option<Box<str>>,
    pub batches: u32,
    pub scanned: u64,
    pub devices: u64,
}

/// Stored campaign summary with parts, counts and reasons.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CampaignRecord {
    pub id: CampaignId,
    pub app: AppName,
    pub name: Option<Box<str>>,
    pub audience: Audience,
    pub has_content: bool,
    pub category: Option<Box<str>>,
    pub urgency: Urgency,
    pub speed: Option<u32>,
    pub lifetime: Millis,
    pub status: CampaignStatus,
    pub started_at: Option<Millis>,
    pub finished_at: Option<Millis>,
    pub story: Story,
    pub parts: Vec<CampaignPartRecord>,
    pub counts: CampaignCounts,
    pub reasons: BTreeMap<Box<str>, u64>,
}

/// One active `campaign_parts` row that is due for feeding, joined with its campaign fields.
#[derive(Debug)]
pub struct DuePart {
    pub campaign_id: CampaignId,
    pub number: u16,
    pub provider: ProviderKind,
    pub zones: Option<Zones>,
    pub starts_at: Millis,
    pub due_at: Millis,
    pub reason: Option<Box<str>>,
    pub cursor: Option<AudienceKey>,
    pub batches: u32,
    pub app: AppName,
    pub name: Option<Box<str>>,
    pub audience: Audience,
    pub content: Content,
    pub category: Option<Box<str>>,
    pub urgency: Urgency,
    pub options: Option<Options>,
    pub replace_id: Option<ReplaceId>,
    pub speed: Option<u32>,
    pub lifetime: Millis,
    pub status: CampaignStatus,
}

/// One `open_messages` batch produced from a fed page.
pub struct FeedBatch {
    pub message: Arc<Message>,
    /// `None` when leased by the feeding node; `Some(reason)` when stored unleased because memory
    /// was full.
    pub waits_reason: Option<Reason>,
}

/// Transaction input for [`Store::feed_part`].
pub struct FeedPart {
    pub campaign_id: CampaignId,
    pub app: AppName,
    pub name: Option<Box<str>>,
    pub campaign_status: CampaignStatus,
    pub part: u16,
    pub old_cursor: Option<AudienceKey>,
    pub new_cursor: Option<AudienceKey>,
    pub next_due: Millis,
    pub part_reason: Option<Reason>,
    pub scanned: u32,
    pub devices: u32,
    pub batches: Vec<FeedBatch>,
    pub node: NodeId,
}

/// Outcome of [`Store::feed_part`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedOutcome {
    /// Cursor CAS succeeded and batches were inserted.
    Fed { part_done: bool },
    /// Another node advanced this part or the campaign was paused/cancelled.
    LostRace,
}

/// Inserts a campaign row.
pub(super) const INSERT_CAMPAIGN: Sql = Sql::same(
    "
        INSERT INTO campaigns (id, app, name, audience, content, category, urgency, options,
            replace_id, speed, lifetime, status, started_at, finished_at, progress_at, story)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
);

/// `$1`: `[[campaign_id_hex, number, provider, zones_json_or_null, starts_at, due_at, state,
/// reason_or_null], ...]`
pub(super) const INSERT_PARTS: Sql = Sql {
    sqlite: "
        INSERT INTO campaign_parts (campaign_id, number, provider, zones, starts_at, due_at,
            state, reason)
        SELECT unhex(value->>0), value->>1, value->>2, value->>3, value->>4, value->>5,
            value->>6, value->>7
        FROM jsonb_each($1)",
    postgres: "
        INSERT INTO campaign_parts (campaign_id, number, provider, zones, starts_at, due_at,
            state, reason)
        SELECT decode(v->>0, 'hex'), (v->>1)::int, (v->>2)::smallint, v->>3, (v->>4)::bigint,
            (v->>5)::bigint, (v->>6)::smallint, v->>7
        FROM jsonb_array_elements($1::jsonb) t(v)",
};

/// Active parts whose `due_at <= $1`, ordered by `due_at`, joined with their campaign.
pub(super) const DUE_PARTS: Sql = Sql {
    sqlite: "
        SELECT lower(hex(p.campaign_id)), p.number, p.provider, p.zones, p.starts_at, p.due_at,
            p.reason, p.cursor_user, p.cursor_device, p.batches,
            c.app, c.name, c.audience, c.content, c.category, c.urgency, c.options,
            lower(hex(c.replace_id)), c.speed, c.lifetime, c.status
        FROM campaign_parts p
        JOIN campaigns c ON c.id = p.campaign_id
        WHERE p.state = 0 AND p.due_at <= $1
        ORDER BY p.due_at
        LIMIT $2",
    postgres: "
        SELECT encode(p.campaign_id, 'hex'), p.number, p.provider, p.zones, p.starts_at, p.due_at,
            p.reason, p.cursor_user, p.cursor_device, p.batches,
            c.app, c.name, c.audience, c.content, c.category, c.urgency, c.options,
            encode(c.replace_id, 'hex'), c.speed, c.lifetime, c.status
        FROM campaign_parts p
        JOIN campaigns c ON c.id = p.campaign_id
        WHERE p.state = 0 AND p.due_at <= $1
        ORDER BY p.due_at
        LIMIT $2",
};

/// Updates only the pause/backpressure reason of an active part.
pub(super) const SET_PART_REASON: Sql = Sql::same(
    "
        UPDATE campaign_parts SET reason = $3
        WHERE campaign_id = $1 AND number = $2 AND state = 0",
);

/// Compare-and-swap cursor update on a part. Returns 0 rows on lost race or pause/cancel.
pub(super) const ADVANCE_PART: Sql = Sql {
    sqlite: "
        UPDATE campaign_parts
        SET cursor_user = $5, cursor_device = $6, due_at = $7, state = $8, reason = $9,
            batches = batches + $10, scanned = scanned + $11, devices = devices + $12
        WHERE campaign_id = $1 AND number = $2 AND state = 0
            AND cursor_user IS $3 AND cursor_device IS $4",
    postgres: "
        UPDATE campaign_parts
        SET cursor_user = $5, cursor_device = $6, due_at = $7, state = $8, reason = $9,
            batches = batches + $10, scanned = scanned + $11, devices = devices + $12
        WHERE campaign_id = $1 AND number = $2 AND state = 0
            AND cursor_user IS NOT DISTINCT FROM $3 AND cursor_device IS NOT DISTINCT FROM $4",
};

/// Transitions a `Scheduled` (0) campaign to `Running` (1) when its first part starts.
pub(super) const START_CAMPAIGN: Sql = Sql::same(
    "
        UPDATE campaigns SET status = 1, started_at = $2, progress_at = $3
        WHERE id = $1 AND status = 0",
);

/// `$1`: `[[id_hex, app, waits_reason_or_null, due_at, recipients, recipient_count, category,
/// urgency, expires_at, content, replace_id_hex, options, campaign_id_hex, accepted_at], ...]`,
/// `$2`: the lease of this node.
pub(super) const INSERT_CAMPAIGN_BATCHES: Sql = Sql {
    sqlite: "
        INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count,
            category, urgency, expires_at, content, replace_id, options, campaign_id, story)
        SELECT unhex(value->>0), value->>1, 2, CASE WHEN value->>2 IS NULL THEN $2 END, value->>3,
            value->4, value->>5, value->>6, value->>7, value->>8, value->9, unhex(value->>10),
            nullif(value->11, 'null'), unhex(value->>12),
            CASE WHEN value->>2 IS NULL THEN NULL
                 ELSE '[[\"waiting\",' || (value->>13) || ',\"' || (value->>2) || '\"]]' END
        FROM jsonb_each($1)
        WHERE EXISTS (SELECT 1 FROM nodes WHERE id = $2 AND lease_until > 0)",
    postgres: "
        INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count,
            category, urgency, expires_at, content, replace_id, options, campaign_id, story)
        SELECT decode(v->>0, 'hex'), v->>1, 2::smallint,
            CASE WHEN v->>2 IS NULL THEN $2::bigint END, (v->>3)::bigint, v->>4, (v->>5)::int,
            v->>6, (v->>7)::smallint, (v->>8)::bigint, v->>9, decode(v->>10, 'hex'),
            nullif(v->>11, 'null'), decode(v->>12, 'hex'),
            CASE WHEN v->>2 IS NULL THEN NULL
                 ELSE '[[\"waiting\",' || (v->>13) || ',\"' || (v->>2) || '\"]]' END
        FROM jsonb_array_elements($1::jsonb) t(v)
        WHERE EXISTS (SELECT 1 FROM nodes WHERE id = $2::bigint AND lease_until > 0 FOR KEY SHARE)",
};

/// `$1`: `[[campaign_id_hex, status, reason, count], ...]`, pre-aggregated per key.
pub(super) const UPSERT_CAMPAIGN_COUNTS: Sql = Sql {
    sqlite: "
        INSERT INTO campaign_counts (campaign_id, status, reason, count)
        SELECT unhex(value->>0), value->>1, value->>2, value->>3
        FROM jsonb_each($1) WHERE true
        ON CONFLICT (campaign_id, status, reason) DO UPDATE SET count = count + excluded.count",
    postgres: "
        INSERT INTO campaign_counts (campaign_id, status, reason, count)
        SELECT decode(v->>0, 'hex'), (v->>1)::smallint, v->>2, (v->>3)::bigint
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT (campaign_id, status, reason)
        DO UPDATE SET count = campaign_counts.count + excluded.count",
};

/// Finishes any `Running` (1) campaign in `$1` that has no non-done parts and no remaining
/// `open_messages` rows (waiting rows keep their `open_messages` row alive until zero).
/// `$1`: `[campaign_id_hex, ...]`, `$2`: now, `$3`: compact story entry JSON.
pub(super) const FINISH_CAMPAIGNS: Sql = Sql {
    sqlite: "
        UPDATE campaigns
        SET status = 3, finished_at = $2, content = NULL, progress_at = NULL,
            story = CASE WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END || $3 || ']'
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))
            AND status = 1
            AND NOT EXISTS (
                SELECT 1 FROM campaign_parts p
                WHERE p.campaign_id = campaigns.id AND p.state <> 2
            )
            AND NOT EXISTS (
                SELECT 1 FROM open_messages o
                WHERE o.campaign_id = campaigns.id AND o.campaign_id IS NOT NULL
            )
        RETURNING lower(hex(id)), app, name",
    postgres: "
        UPDATE campaigns
        SET status = 3, finished_at = $2, content = NULL, progress_at = NULL,
            story = CASE WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END || $3::text || ']'
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND status = 1
            AND (SELECT 1 FROM campaign_parts p
                 WHERE p.campaign_id = ANY(ARRAY[campaigns.id]) AND p.state <> 2 LIMIT 1) IS NULL
            AND (SELECT 1 FROM open_messages o
                 WHERE o.campaign_id = ANY(ARRAY[campaigns.id])
                     AND o.campaign_id IS NOT NULL LIMIT 1) IS NULL
        RETURNING encode(id, 'hex'), app, name",
};

/// Recent running campaigns of an app, using `campaigns_app (app, id)`.
pub(super) const FIND_RUNNING_CAMPAIGNS: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)) FROM campaigns
        WHERE app = $1 AND id >= $2 AND status = 1
        ORDER BY id DESC
        LIMIT $3",
    postgres: "
        SELECT encode(id, 'hex') FROM campaigns
        WHERE app = $1 AND id >= $2 AND status = 1
        ORDER BY id DESC
        LIMIT $3",
};

pub(super) const GET_CAMPAIGN: Sql = Sql::same(
    "
        SELECT app, name, audience, CASE WHEN content IS NOT NULL THEN 1 ELSE 0 END, category,
            urgency, speed, lifetime, status, started_at, finished_at, story
        FROM campaigns
        WHERE id = $1 AND app = $2",
);

pub(super) const LOCK_CAMPAIGN: Sql = Sql {
    sqlite: GET_CAMPAIGN.sqlite,
    postgres: "
        SELECT app, name, audience, CASE WHEN content IS NOT NULL THEN 1 ELSE 0 END, category,
            urgency, speed, lifetime, status, started_at, finished_at, story
        FROM campaigns
        WHERE id = $1 AND app = $2
        FOR UPDATE",
};

pub(super) const GET_PARTS: Sql = Sql::same(
    "
        SELECT number, provider, starts_at, due_at, state, reason, cursor_user, cursor_device,
            batches, scanned, devices
        FROM campaign_parts
        WHERE campaign_id = $1
        ORDER BY number",
);

pub(super) const GET_COUNTS: Sql = Sql::same(
    "
        SELECT status, reason, count
        FROM campaign_counts
        WHERE campaign_id = $1",
);

pub(super) const PAUSE_CAMPAIGN: Sql = Sql {
    sqlite: "
        UPDATE campaigns
        SET status = 2, progress_at = NULL,
            story = CASE WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END || $2 || ']'
        WHERE id = $1 AND status IN (0, 1)",
    postgres: "
        UPDATE campaigns
        SET status = 2, progress_at = NULL,
            story = CASE WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END || $2::text || ']'
        WHERE id = $1 AND status IN (0, 1)",
};

pub(super) const PAUSE_PARTS: Sql = Sql::same(
    "
        UPDATE campaign_parts SET state = 1, reason = 'campaign_paused'
        WHERE campaign_id = $1 AND state = 0",
);

pub(super) const RESUME_CAMPAIGN: Sql = Sql::same(
    "
        UPDATE campaigns
        SET status = 1, started_at = COALESCE(started_at, $2), progress_at = $3
        WHERE id = $1 AND status = 2",
);

pub(super) const RESUME_PARTS: Sql = Sql::same(
    "
        UPDATE campaign_parts
        SET state = 0, due_at = CASE WHEN starts_at > $2 THEN starts_at ELSE $2 END, reason = NULL
        WHERE campaign_id = $1 AND state = 1",
);

pub(super) const CANCEL_CAMPAIGN: Sql = Sql {
    sqlite: "
        UPDATE campaigns
        SET status = 4, finished_at = $2, content = NULL, progress_at = NULL,
            story = CASE WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END || $3 || ']'
        WHERE id = $1 AND status IN (0, 1, 2)",
    postgres: "
        UPDATE campaigns
        SET status = 4, finished_at = $2, content = NULL, progress_at = NULL,
            story = CASE WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END || $3::text || ']'
        WHERE id = $1 AND status IN (0, 1, 2)",
};

pub(super) const CANCEL_PARTS: Sql = Sql::same(
    "
        UPDATE campaign_parts SET state = 2, reason = 'campaign_cancelled'
        WHERE campaign_id = $1 AND state <> 2",
);

pub(super) const FIND_CAMPAIGN_BATCHES: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), lease, due_at, recipients, done
        FROM open_messages
        WHERE campaign_id = $1 AND campaign_id IS NOT NULL",
    postgres: "
        SELECT encode(id, 'hex'), lease, due_at, recipients, done
        FROM open_messages
        WHERE campaign_id = $1 AND campaign_id IS NOT NULL
        FOR UPDATE",
};

pub(super) const CANCEL_BATCH_WAITS: Sql =
    Sql::same("DELETE FROM waiting WHERE message_id = $1 AND lease IS NULL");

pub(super) const COUNT_BATCH_WAITS: Sql =
    Sql::same("SELECT count(*) FROM waiting WHERE message_id = $1");

pub(super) const MARK_BATCH_CANCELLED: Sql =
    Sql::same("UPDATE open_messages SET due_at = NULL, waiting = $2, done = $3 WHERE id = $1");

pub(super) const ADJUST_BATCH_WAITING: Sql =
    Sql::same("UPDATE open_messages SET waiting = waiting - $2 WHERE id = $1");

pub(super) const DELETE_BATCH: Sql = Sql::same("DELETE FROM open_messages WHERE id = $1");

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, INSERT_CAMPAIGN),
    (super::sql::PlanKind::Batch, INSERT_PARTS),
    (super::sql::PlanKind::Batch, SET_PART_REASON),
    (super::sql::PlanKind::Batch, ADVANCE_PART),
    (super::sql::PlanKind::Batch, START_CAMPAIGN),
    (super::sql::PlanKind::Batch, INSERT_CAMPAIGN_BATCHES),
    (super::sql::PlanKind::Batch, UPSERT_CAMPAIGN_COUNTS),
    (super::sql::PlanKind::Batch, FINISH_CAMPAIGNS),
    (super::sql::PlanKind::Batch, LOCK_CAMPAIGN),
    (super::sql::PlanKind::Batch, PAUSE_CAMPAIGN),
    (super::sql::PlanKind::Batch, PAUSE_PARTS),
    (super::sql::PlanKind::Batch, RESUME_CAMPAIGN),
    (super::sql::PlanKind::Batch, RESUME_PARTS),
    (super::sql::PlanKind::Batch, CANCEL_CAMPAIGN),
    (super::sql::PlanKind::Batch, CANCEL_PARTS),
    (super::sql::PlanKind::Batch, FIND_CAMPAIGN_BATCHES),
    (super::sql::PlanKind::Batch, CANCEL_BATCH_WAITS),
    (super::sql::PlanKind::Batch, COUNT_BATCH_WAITS),
    (super::sql::PlanKind::Batch, MARK_BATCH_CANCELLED),
    (super::sql::PlanKind::Batch, ADJUST_BATCH_WAITING),
    (super::sql::PlanKind::Batch, DELETE_BATCH),
    (super::sql::PlanKind::Reader, DUE_PARTS),
    (super::sql::PlanKind::Reader, FIND_RUNNING_CAMPAIGNS),
    (super::sql::PlanKind::Reader, GET_CAMPAIGN),
    (super::sql::PlanKind::Reader, GET_PARTS),
    (super::sql::PlanKind::Reader, GET_COUNTS),
];

/// Upserts pre-aggregated `(campaign_id, status, reason) -> count` increments into
/// `campaign_counts` in one JSON-batch statement.
pub(super) async fn upsert_campaign_counts(
    connection: &mut AnyConnection,
    engine: Engine,
    counts: &BTreeMap<(CampaignId, Status, Option<Reason>), u64>,
) -> sqlx::Result<()> {
    if counts.is_empty() {
        return Ok(());
    }
    let mut rows = Rows::default();
    for (&(campaign_id, status, reason), &count) in counts {
        if count == 0 {
            continue;
        }
        rows.push(&(
            campaign_id.hex(),
            status.number(),
            reason.map_or("", Reason::code),
            count,
        ));
    }
    if rows.is_empty() {
        return Ok(());
    }
    sqlx::query(UPSERT_CAMPAIGN_COUNTS.text(engine))
        .bind(rows.text())
        .execute(connection)
        .await?;
    Ok(())
}

impl Store {
    /// Creates a campaign and all of its provider/moment parts in one transaction, with optional
    /// idempotency-key deduplication.
    pub async fn create_campaign(
        &self,
        campaign: NewCampaign,
        key: Option<IdempotencyKey>,
        at: Millis,
    ) -> Result<CreatedCampaign, StoreError> {
        let engine = self.engine;
        let events = self.events.clone();
        let input = (campaign, key, at);
        self.writer
            .run(
                Queue::Other,
                input,
                move |(campaign, key, at), connection| {
                    let events = events.clone();
                    Box::pin(async move {
                        if let Some(key) = key {
                            let key_rows = Rows::of([(
                                Hex::of(&key.key_hash),
                                Hex::of(&key.request_hash),
                                campaign.id.hex(),
                                1_u32,
                            )]);
                            let inserted = sqlx::query(sql::KEYS.text(engine))
                                .bind(key_rows.text())
                                .execute(&mut *connection)
                                .await?
                                .rows_affected();
                            if inserted == 0 {
                                let hashes = Rows::of([Hex::of(&key.key_hash)]);
                                let answer = sqlx::query(sql::FIND_KEYS.text(engine))
                                    .bind(hashes.text())
                                    .fetch_one(&mut *connection)
                                    .await?;
                                let found = row::list::<(&str, &str, &str, u32)>(&answer, 0)?;
                                if let Some((_, request_hash, first, _)) = found.first() {
                                    let stored_req =
                                        MessageId::from_hex(request_hash).map_err(row::wrong(0))?;
                                    let stored_id =
                                        CampaignId::from_hex(first).map_err(row::wrong(0))?;
                                    return Ok(if stored_req.0 == key.request_hash {
                                        CreatedCampaign::Repeated(stored_id)
                                    } else {
                                        CreatedCampaign::Conflict
                                    });
                                }
                            }
                        }

                        let starts_now = campaign.parts.iter().any(|part| part.starts_at <= *at);
                        let (status, started_at, finished_at, progress_at, content_json) =
                            if campaign.parts.is_empty() {
                                (
                                    CampaignStatus::Finished,
                                    Some(*at),
                                    Some(*at),
                                    None,
                                    None::<String>,
                                )
                            } else if starts_now {
                                (
                                    CampaignStatus::Running,
                                    Some(*at),
                                    None,
                                    Some(at.saturating_add(PROGRESS_INTERVAL_MS)),
                                    Some(to_json(&campaign.content)),
                                )
                            } else {
                                (
                                    CampaignStatus::Scheduled,
                                    None,
                                    None,
                                    None,
                                    Some(to_json(&campaign.content)),
                                )
                            };

                        let audience_json = to_json(&campaign.audience);
                        let options_json = campaign.options.as_ref().map(to_json);
                        sqlx::query(INSERT_CAMPAIGN.text(engine))
                            .bind(campaign.id.0.to_vec())
                            .bind(&*campaign.app)
                            .bind(campaign.name.as_deref())
                            .bind(&audience_json)
                            .bind(content_json.as_deref())
                            .bind(campaign.category.as_deref())
                            .bind(campaign.urgency.number())
                            .bind(options_json.as_deref())
                            .bind(campaign.replace_id.map(|id| id.0.to_vec()))
                            .bind(campaign.speed.map(i64::from))
                            .bind(campaign.lifetime)
                            .bind(status.number())
                            .bind(started_at)
                            .bind(finished_at)
                            .bind(progress_at)
                            .bind(None::<&str>)
                            .execute(&mut *connection)
                            .await?;

                        if !campaign.parts.is_empty() {
                            let mut part_rows = Rows::default();
                            for part in &campaign.parts {
                                let zones = part.zones.as_ref().map(to_json);
                                let reason =
                                    (part.starts_at > *at).then_some(Reason::Scheduled.code());
                                part_rows.push(&(
                                    campaign.id.hex(),
                                    i64::from(part.number),
                                    part.provider.number(),
                                    zones,
                                    part.starts_at,
                                    part.due_at,
                                    PartState::Active.number(),
                                    reason,
                                ));
                            }
                            let inserted = sqlx::query(INSERT_PARTS.text(engine))
                                .bind(part_rows.text())
                                .execute(&mut *connection)
                                .await?
                                .rows_affected();
                            row::expect(inserted, part_rows.count())?;
                        }

                        let empty_reasons = BTreeMap::new();
                        let mut emitted = Vec::new();
                        if matches!(status, CampaignStatus::Running | CampaignStatus::Finished) {
                            emitted.extend(events.campaign_state(&CampaignStateEvent {
                                kind: EventKind::CampaignStarted,
                                app: &campaign.app,
                                id: campaign.id,
                                name: campaign.name.as_deref(),
                                reason: None,
                                counts: CampaignEventCounts::default(),
                                reasons: &empty_reasons,
                                at: *at,
                            }));
                        }
                        if status == CampaignStatus::Finished {
                            emitted.extend(events.campaign_state(&CampaignStateEvent {
                                kind: EventKind::CampaignFinished,
                                app: &campaign.app,
                                id: campaign.id,
                                name: campaign.name.as_deref(),
                                reason: None,
                                counts: CampaignEventCounts::default(),
                                reasons: &empty_reasons,
                                at: *at,
                            }));
                        }
                        if !emitted.is_empty() {
                            let event_batches = batches(emitted, *at);
                            insert_events(connection, engine, &event_batches, None, *at).await?;
                        }

                        Ok(CreatedCampaign::Stored)
                    })
                },
            )
            .await
    }

    /// Reads one campaign with all its parts, counts and reasons.
    pub async fn campaign(
        &self,
        app: &AppName,
        id: CampaignId,
    ) -> Result<Option<CampaignRecord>, StoreError> {
        let engine = self.engine;
        let app = app.clone();
        self.read(async move |connection| read_campaign(connection, engine, &app, id, false).await)
            .await
    }

    /// Pauses a `Scheduled` or `Running` campaign. Active parts stop feeding; already-queued
    /// batches finish naturally.
    pub async fn pause_campaign(
        &self,
        app: &AppName,
        id: CampaignId,
    ) -> Result<CampaignChange, StoreError> {
        let engine = self.engine;
        let events = self.events.clone();
        let input = (app.clone(), id, now());
        self.writer
            .run(Queue::Other, input, move |(app, id, at), connection| {
                let events = events.clone();
                Box::pin(async move {
                    let Some(mut record) =
                        read_campaign(connection, engine, app, *id, true).await?
                    else {
                        return Ok(CampaignChange::NotFound);
                    };
                    if matches!(
                        record.status,
                        CampaignStatus::Finished | CampaignStatus::Cancelled
                    ) {
                        return Ok(CampaignChange::AlreadyFinished(record.status));
                    }
                    if record.status == CampaignStatus::Paused {
                        return Ok(CampaignChange::Changed(Box::new(record)));
                    }
                    let entry = Entry::waiting(*at, Reason::CampaignPaused, None).compact();
                    sqlx::query(PAUSE_CAMPAIGN.text(engine))
                        .bind(id.0.to_vec())
                        .bind(&entry)
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query(PAUSE_PARTS.text(engine))
                        .bind(id.0.to_vec())
                        .execute(&mut *connection)
                        .await?;
                    record = read_campaign(connection, engine, app, *id, false)
                        .await?
                        .expect("campaign exists");
                    let known_reasons = known_reason_counts(&record.reasons);
                    let emitted: Vec<_> = events
                        .campaign_state(&CampaignStateEvent {
                            kind: EventKind::CampaignPaused,
                            app: &record.app,
                            id: record.id,
                            name: record.name.as_deref(),
                            reason: Some(Reason::CampaignPaused),
                            counts: record.counts.to_event_counts(),
                            reasons: &known_reasons,
                            at: *at,
                        })
                        .into_iter()
                        .collect();
                    if !emitted.is_empty() {
                        insert_events(connection, engine, &batches(emitted, *at), None, *at)
                            .await?;
                    }
                    Ok(CampaignChange::Changed(Box::new(record)))
                })
            })
            .await
    }

    /// Resumes a `Paused` campaign. Paused parts become active with `due_at = max(starts_at, now)`
    /// and `reason = NULL`.
    pub async fn resume_campaign(
        &self,
        app: &AppName,
        id: CampaignId,
    ) -> Result<CampaignChange, StoreError> {
        let engine = self.engine;
        let events = self.events.clone();
        let input = (app.clone(), id, now());
        self.writer
            .run(Queue::Other, input, move |(app, id, at), connection| {
                let events = events.clone();
                Box::pin(async move {
                    let Some(mut record) =
                        read_campaign(connection, engine, app, *id, true).await?
                    else {
                        return Ok(CampaignChange::NotFound);
                    };
                    if matches!(
                        record.status,
                        CampaignStatus::Finished | CampaignStatus::Cancelled
                    ) {
                        return Ok(CampaignChange::AlreadyFinished(record.status));
                    }
                    if record.status != CampaignStatus::Paused {
                        return Ok(CampaignChange::Changed(Box::new(record)));
                    }
                    let progress_at = at.saturating_add(PROGRESS_INTERVAL_MS);
                    sqlx::query(RESUME_CAMPAIGN.text(engine))
                        .bind(id.0.to_vec())
                        .bind(*at)
                        .bind(progress_at)
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query(RESUME_PARTS.text(engine))
                        .bind(id.0.to_vec())
                        .bind(*at)
                        .execute(&mut *connection)
                        .await?;
                    record = read_campaign(connection, engine, app, *id, false)
                        .await?
                        .expect("campaign exists");
                    let known_reasons = known_reason_counts(&record.reasons);
                    let emitted: Vec<_> = events
                        .campaign_state(&CampaignStateEvent {
                            kind: EventKind::CampaignResumed,
                            app: &record.app,
                            id: record.id,
                            name: record.name.as_deref(),
                            reason: None,
                            counts: record.counts.to_event_counts(),
                            reasons: &known_reasons,
                            at: *at,
                        })
                        .into_iter()
                        .collect();
                    if !emitted.is_empty() {
                        insert_events(connection, engine, &batches(emitted, *at), None, *at)
                            .await?;
                    }
                    Ok(CampaignChange::Changed(Box::new(record)))
                })
            })
            .await
    }

    /// Cancels a campaign: marks non-done parts `Done` (`campaign_cancelled`), cancels unleased
    /// `open_messages` batches and unleased `waiting` rows, records `campaign_cancelled` counts,
    /// clears `content`, and emits `campaign.cancelled`.
    pub async fn cancel_campaign(
        &self,
        app: &AppName,
        id: CampaignId,
    ) -> Result<CampaignChange, StoreError> {
        let engine = self.engine;
        let events = self.events.clone();
        let input = (app.clone(), id, now());
        let (change, cancelled_deliveries) = self
            .writer
            .run(Queue::Other, input, move |(app, id, at), connection| {
                let events = events.clone();
                Box::pin(async move {
                    let Some(record) = read_campaign(connection, engine, app, *id, true).await?
                    else {
                        return Ok((CampaignChange::NotFound, 0_u64));
                    };
                    if matches!(
                        record.status,
                        CampaignStatus::Finished | CampaignStatus::Cancelled
                    ) {
                        return Ok((CampaignChange::AlreadyFinished(record.status), 0_u64));
                    }
                    let mut entry = Entry::new(Step::Cancelled, *at);
                    entry.reason = Some(Reason::CampaignCancelled.into());
                    sqlx::query(CANCEL_CAMPAIGN.text(engine))
                        .bind(id.0.to_vec())
                        .bind(*at)
                        .bind(entry.compact())
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query(CANCEL_PARTS.text(engine))
                        .bind(id.0.to_vec())
                        .execute(&mut *connection)
                        .await?;

                    let open_rows = sqlx::query(FIND_CAMPAIGN_BATCHES.text(engine))
                        .bind(id.0.to_vec())
                        .fetch_all(&mut *connection)
                        .await?;
                    let mut total_cancelled: u64 = 0;
                    for open in &open_rows {
                        let batch_id = row::message_id(open, 0)?;
                        let lease: Option<NodeId> = open.try_get(1)?;
                        let due_at: Option<Millis> = open.try_get(2)?;
                        let recipients: Vec<Recipient> = row::json(open, 3).unwrap_or_default();
                        let done = Positions::parse(open.try_get(4)?);

                        let deleted_waits = sqlx::query(CANCEL_BATCH_WAITS.text(engine))
                            .bind(batch_id.0.to_vec())
                            .execute(&mut *connection)
                            .await?
                            .rows_affected();
                        total_cancelled += deleted_waits;

                        if lease.is_none() {
                            let mut newly_done = Vec::new();
                            if due_at.is_some() {
                                for (index, recipient) in recipients.iter().enumerate() {
                                    if !recipient.user.is_empty()
                                        && let Ok(pos) = u16::try_from(index)
                                        && !done.contains(pos)
                                    {
                                        newly_done.push(pos);
                                    }
                                }
                            }
                            total_cancelled += newly_done.len() as u64;
                            let remaining_waits: i64 = sqlx::query(COUNT_BATCH_WAITS.text(engine))
                                .bind(batch_id.0.to_vec())
                                .fetch_one(&mut *connection)
                                .await?
                                .try_get(0)?;
                            if remaining_waits == 0 {
                                sqlx::query(DELETE_BATCH.text(engine))
                                    .bind(batch_id.0.to_vec())
                                    .execute(&mut *connection)
                                    .await?;
                            } else {
                                let mut all_done = done.format();
                                all_done.push_str(&compact_positions(newly_done));
                                sqlx::query(MARK_BATCH_CANCELLED.text(engine))
                                    .bind(batch_id.0.to_vec())
                                    .bind(remaining_waits)
                                    .bind(&all_done)
                                    .execute(&mut *connection)
                                    .await?;
                            }
                        } else if deleted_waits > 0 {
                            sqlx::query(ADJUST_BATCH_WAITING.text(engine))
                                .bind(batch_id.0.to_vec())
                                .bind(deleted_waits as i64)
                                .execute(&mut *connection)
                                .await?;
                        }
                    }

                    if total_cancelled > 0 {
                        let counts = BTreeMap::from([(
                            (*id, Status::Cancelled, Some(Reason::CampaignCancelled)),
                            total_cancelled,
                        )]);
                        upsert_campaign_counts(connection, engine, &counts).await?;
                    }

                    let record = read_campaign(connection, engine, app, *id, false)
                        .await?
                        .expect("campaign exists");
                    let known_reasons = known_reason_counts(&record.reasons);
                    let emitted: Vec<_> = events
                        .campaign_state(&CampaignStateEvent {
                            kind: EventKind::CampaignCancelled,
                            app: &record.app,
                            id: record.id,
                            name: record.name.as_deref(),
                            reason: Some(Reason::CampaignCancelled),
                            counts: record.counts.to_event_counts(),
                            reasons: &known_reasons,
                            at: *at,
                        })
                        .into_iter()
                        .collect();
                    if !emitted.is_empty() {
                        insert_events(connection, engine, &batches(emitted, *at), None, *at)
                            .await?;
                    }
                    Ok((CampaignChange::Changed(Box::new(record)), total_cancelled))
                })
            })
            .await?;

        if cancelled_deliveries > 0 {
            self.count_ended(
                app,
                Status::Cancelled,
                Reason::CampaignCancelled,
                cancelled_deliveries,
            );
        }
        Ok(change)
    }

    /// Reads active campaign parts whose `due_at <= now`, ordered by `due_at`.
    pub async fn due_campaign_parts(
        &self,
        at: Millis,
        limit: u32,
    ) -> Result<Vec<DuePart>, StoreError> {
        let query = sqlx::query(self.text(DUE_PARTS))
            .bind(at)
            .bind(i64::from(limit));
        let rows = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;
        let mut parts = Vec::with_capacity(rows.len());
        for item in &rows {
            let Ok(part) = row::read(|| read_due_part(item)) else {
                continue;
            };
            // Skip rows whose campaign is no longer Scheduled or Running (e.g. concurrent cancel).
            if !matches!(
                part.status,
                CampaignStatus::Scheduled | CampaignStatus::Running
            ) {
                continue;
            }
            parts.push(part);
        }
        Ok(parts)
    }

    /// Records why an active part is currently paused by backpressure (or clears it with `None`).
    pub async fn set_part_reason(
        &self,
        campaign_id: CampaignId,
        part: u16,
        reason: Option<Reason>,
    ) -> Result<(), StoreError> {
        let text = self.text(SET_PART_REASON);
        let input = (campaign_id, part, reason);
        self.writer
            .run(
                Queue::Other,
                input,
                move |(id, part, reason), connection| {
                    Box::pin(async move {
                        sqlx::query(text)
                            .bind(id.0.to_vec())
                            .bind(i64::from(*part))
                            .bind(reason.map(Reason::code))
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await
    }

    /// Commits one fed page of a campaign part in a single transaction: compare-and-swap cursor,
    /// transition `Scheduled -> Running` if needed, and insert all `open_messages` batches.
    pub async fn feed_part(&self, feed: FeedPart) -> Result<FeedOutcome, StoreError> {
        let app = feed.app.clone();
        let devices = feed.devices;
        let campaign_id = feed.campaign_id;
        let has_batches = !feed.batches.is_empty();
        let leased_ids: Vec<MessageId> = feed
            .batches
            .iter()
            .filter(|batch| batch.waits_reason.is_none())
            .map(|batch| batch.message.id)
            .collect();
        let mut claim = self.unclaimed.accepting(leased_ids);
        let engine = self.engine;
        let events = self.events.clone();
        let at = now();

        let outcome = self
            .writer
            .run(Queue::Other, feed, move |feed, connection| {
                let events = events.clone();
                Box::pin(async move {
                    let part_done = feed.new_cursor.is_none();
                    let next_state = if part_done {
                        PartState::Done
                    } else {
                        PartState::Active
                    };
                    let old_user = feed.old_cursor.as_ref().map(|k| &*k.user);
                    let old_device = feed.old_cursor.as_ref().map(|k| &*k.device);
                    let new_user = feed.new_cursor.as_ref().map(|k| &*k.user);
                    let new_device = feed.new_cursor.as_ref().map(|k| &*k.device);
                    let updated = sqlx::query(ADVANCE_PART.text(engine))
                        .bind(feed.campaign_id.0.to_vec())
                        .bind(i64::from(feed.part))
                        .bind(old_user)
                        .bind(old_device)
                        .bind(new_user)
                        .bind(new_device)
                        .bind(feed.next_due)
                        .bind(next_state.number())
                        .bind(feed.part_reason.map(Reason::code))
                        .bind(feed.batches.len() as i64)
                        .bind(i64::from(feed.scanned))
                        .bind(i64::from(feed.devices))
                        .execute(&mut *connection)
                        .await?
                        .rows_affected();
                    if updated == 0 {
                        return Ok(FeedOutcome::LostRace);
                    }

                    if feed.campaign_status == CampaignStatus::Scheduled {
                        let started = sqlx::query(START_CAMPAIGN.text(engine))
                            .bind(feed.campaign_id.0.to_vec())
                            .bind(at)
                            .bind(at.saturating_add(PROGRESS_INTERVAL_MS))
                            .execute(&mut *connection)
                            .await?
                            .rows_affected();
                        if started > 0 {
                            let empty_reasons = BTreeMap::new();
                            let emitted: Vec<_> = events
                                .campaign_state(&CampaignStateEvent {
                                    kind: EventKind::CampaignStarted,
                                    app: &feed.app,
                                    id: feed.campaign_id,
                                    name: feed.name.as_deref(),
                                    reason: None,
                                    counts: CampaignEventCounts::default(),
                                    reasons: &empty_reasons,
                                    at,
                                })
                                .into_iter()
                                .collect();
                            if !emitted.is_empty() {
                                insert_events(connection, engine, &batches(emitted, at), None, at)
                                    .await?;
                            }
                        }
                    }

                    if !feed.batches.is_empty() {
                        let mut rows = Rows::default();
                        for batch in &feed.batches {
                            let message = &batch.message;
                            rows.push(&(
                                message.id.hex(),
                                &message.app,
                                batch.waits_reason.map(Reason::code),
                                at,
                                &message.recipients,
                                message.recipients.len(),
                                &message.category,
                                message.urgency.number(),
                                message.expires_at,
                                &message.content,
                                message.replace_id.map(|id| Hex::of(&id.0)),
                                message.options.as_deref(),
                                feed.campaign_id.hex(),
                                at,
                            ));
                        }
                        let inserted = sqlx::query(INSERT_CAMPAIGN_BATCHES.text(engine))
                            .bind(rows.text())
                            .bind(feed.node)
                            .execute(&mut *connection)
                            .await?
                            .rows_affected();
                        row::expect(inserted, rows.count())?;
                    }

                    Ok(FeedOutcome::Fed { part_done })
                })
            })
            .await;

        match &outcome {
            Ok(FeedOutcome::Fed { part_done }) => {
                claim.settle();
                if devices > 0 {
                    self.metrics.campaign_devices(&app, u64::from(devices));
                }
                // Run completion detection OUTSIDE the transaction when the part finished without
                // producing any new batch (e.g. an empty final page).
                if *part_done && !has_batches {
                    let _ = self.finish_campaigns_of(&[campaign_id]).await;
                }
            }
            Ok(FeedOutcome::LostRace) => claim.settle(),
            Err(error) if !matches!(error, StoreError::Unconfirmed(_)) => claim.settle(),
            Err(_) => {}
        }
        outcome
    }

    /// Finishes any `Running` campaign in `ids` that has no non-done parts and no remaining
    /// `open_messages` rows. Must be called AFTER the commit that deleted a batch or finished a
    /// part, never inside that commit.
    pub async fn finish_campaigns_of(&self, ids: &[CampaignId]) -> Result<u64, StoreError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let unique: BTreeSet<CampaignId> = ids.iter().copied().collect();
        let id_rows = Rows::of(unique.into_iter().map(CampaignId::hex));
        let engine = self.engine;
        let events = self.events.clone();
        let at = now();
        let entry = Entry::new(Step::Accepted, at).compact();
        self.writer
            .run(
                Queue::Other,
                (id_rows, entry),
                move |(id_rows, entry), connection| {
                    let events = events.clone();
                    Box::pin(async move {
                        let finished = sqlx::query(FINISH_CAMPAIGNS.text(engine))
                            .bind(id_rows.text())
                            .bind(at)
                            .bind(entry)
                            .fetch_all(&mut *connection)
                            .await?;
                        if finished.is_empty() {
                            return Ok(0_u64);
                        }
                        let mut emitted = Vec::new();
                        for item in &finished {
                            let cid =
                                CampaignId::from_hex(item.try_get(0)?).map_err(row::wrong(0))?;
                            let app = row::text(item, 1)?;
                            let name = row::optional_text(item, 2)?;
                            let (counts, reasons) =
                                read_campaign_totals(connection, engine, cid).await?;
                            let known_reasons = known_reason_counts(&reasons);
                            emitted.extend(events.campaign_state(&CampaignStateEvent {
                                kind: EventKind::CampaignFinished,
                                app: &app,
                                id: cid,
                                name: name.as_deref(),
                                reason: None,
                                counts: counts.to_event_counts(),
                                reasons: &known_reasons,
                                at,
                            }));
                        }
                        if !emitted.is_empty() {
                            insert_events(connection, engine, &batches(emitted, at), None, at)
                                .await?;
                        }
                        Ok(finished.len() as u64)
                    })
                },
            )
            .await
    }

    /// Periodic sweep (called every ~10 s by the feeder) that checks running campaigns of the given
    /// apps and finishes any whose parts and batches are all complete. Also updates the
    /// `campaign_running` gauge per app.
    pub async fn finish_running_campaigns(&self, apps: &[AppName]) -> Result<u64, StoreError> {
        let since = CampaignId::first_at(now().saturating_sub(RUNNING_SWEEP_WINDOW_MS));
        let mut candidates = Vec::new();
        let mut per_app: Vec<(&AppName, u64)> = Vec::with_capacity(apps.len());
        for app in apps {
            let query = sqlx::query(self.text(FIND_RUNNING_CAMPAIGNS))
                .bind(&**app)
                .bind(since.0.to_vec())
                .bind(RUNNING_SWEEP_LIMIT);
            let rows = self
                .read(async |connection| query.fetch_all(connection).await)
                .await?;
            let count = rows.len() as u64;
            per_app.push((app, count));
            for item in &rows {
                let digits: &str = item
                    .try_get(0)
                    .map_err(|error| self.engine.failure(error))?;
                if let Ok(cid) = CampaignId::from_hex(digits) {
                    candidates.push((app, cid));
                }
            }
        }
        let ids: Vec<CampaignId> = candidates.iter().map(|(_, id)| *id).collect();
        let finished = if ids.is_empty() {
            0
        } else {
            self.finish_campaigns_of(&ids).await?
        };
        for (app, count) in per_app {
            let remaining = if finished > 0 {
                count.saturating_sub(finished)
            } else {
                count
            };
            self.metrics.campaign_running(app, remaining);
        }
        Ok(finished)
    }
}

fn known_reason_counts(reasons: &BTreeMap<Box<str>, u64>) -> BTreeMap<Reason, u64> {
    reasons
        .iter()
        .filter_map(|(code, &count)| match StoredReason::read(code) {
            StoredReason::Known(reason) => Some((reason, count)),
            StoredReason::Unknown(_) => None,
        })
        .collect()
}

fn read_due_part(item: &sqlx::any::AnyRow) -> sqlx::Result<DuePart> {
    let campaign_id = CampaignId::from_hex(item.try_get(0)?).map_err(row::wrong(0))?;
    let number: u16 = row::number(item, 1)?;
    let provider: ProviderKind = row::number(item, 2)?;
    let zones: Option<Zones> = row::optional_json(item, 3)?;
    let starts_at: Millis = row::number(item, 4)?;
    let due_at: Millis = row::number(item, 5)?;
    let reason = row::optional_text(item, 6)?;
    let cursor_user = row::optional_text(item, 7)?;
    let cursor_device = row::optional_text(item, 8)?;
    let cursor = cursor_user
        .zip(cursor_device)
        .map(|(user, device)| AudienceKey { user, device });
    let batches: u32 = row::number(item, 9)?;
    let app: AppName = item.try_get::<&str, _>(10)?.into();
    let name = row::optional_text(item, 11)?;
    let audience: Audience = row::json(item, 12)?;
    let content: Content = row::json(item, 13)?;
    let category = row::optional_text(item, 14)?;
    let urgency: Urgency = row::number(item, 15)?;
    let options: Option<Options> = row::optional_json(item, 16)?;
    let replace_digits: Option<&str> = item.try_get(17)?;
    let replace_id = replace_digits
        .filter(|digits| !digits.is_empty())
        .map(|digits| MessageId::from_hex(digits).map(|id| ReplaceId(id.0)))
        .transpose()
        .map_err(row::wrong(17))?;
    let speed: Option<u32> = row::optional_number(item, 18)?;
    let lifetime: Millis = row::number(item, 19)?;
    let status: CampaignStatus = row::number(item, 20)?;
    Ok(DuePart {
        campaign_id,
        number,
        provider,
        zones,
        starts_at,
        due_at,
        reason,
        cursor,
        batches,
        app,
        name,
        audience,
        content,
        category,
        urgency,
        options,
        replace_id,
        speed,
        lifetime,
        status,
    })
}

async fn read_campaign(
    connection: &mut AnyConnection,
    engine: Engine,
    app: &AppName,
    id: CampaignId,
    for_update: bool,
) -> sqlx::Result<Option<CampaignRecord>> {
    let sql = if for_update {
        LOCK_CAMPAIGN
    } else {
        GET_CAMPAIGN
    };
    let Some(item) = sqlx::query(sql.text(engine))
        .bind(id.0.to_vec())
        .bind(&**app)
        .fetch_optional(&mut *connection)
        .await?
    else {
        return Ok(None);
    };
    let app_name: AppName = item.try_get::<&str, _>(0)?.into();
    let name = row::optional_text(&item, 1)?;
    let audience: Audience = row::json(&item, 2)?;
    let has_content = row::number::<i64>(&item, 3)? == 1;
    let category = row::optional_text(&item, 4)?;
    let urgency: Urgency = row::number(&item, 5)?;
    let speed: Option<u32> = row::optional_number(&item, 6)?;
    let lifetime: Millis = row::number(&item, 7)?;
    let status: CampaignStatus = row::number(&item, 8)?;
    let started_at: Option<Millis> = row::optional_number(&item, 9)?;
    let finished_at: Option<Millis> = row::optional_number(&item, 10)?;
    let story = row::story(&item, 11, MessageId(id.0));

    let part_rows = sqlx::query(GET_PARTS.text(engine))
        .bind(id.0.to_vec())
        .fetch_all(&mut *connection)
        .await?;
    let mut parts = Vec::with_capacity(part_rows.len());
    let mut counts = CampaignCounts::default();
    for p in &part_rows {
        let scanned: u64 = row::number(p, 9)?;
        let devices: u64 = row::number(p, 10)?;
        counts.scanned += scanned;
        counts.devices += devices;
        parts.push(CampaignPartRecord {
            number: row::number(p, 0)?,
            provider: row::number(p, 1)?,
            starts_at: row::number(p, 2)?,
            due_at: row::number(p, 3)?,
            state: row::number(p, 4)?,
            reason: row::reason(p, 5)?,
            cursor_user: row::optional_text(p, 6)?,
            cursor_device: row::optional_text(p, 7)?,
            batches: row::number(p, 8)?,
            scanned,
            devices,
        });
    }

    let (delivery_counts, reasons) = read_delivery_counts(connection, engine, id).await?;
    counts.accepted = delivery_counts.accepted;
    counts.failed = delivery_counts.failed;
    counts.stopped = delivery_counts.stopped;

    Ok(Some(CampaignRecord {
        id,
        app: app_name,
        name,
        audience,
        has_content,
        category,
        urgency,
        speed,
        lifetime,
        status,
        started_at,
        finished_at,
        story,
        parts,
        counts,
        reasons,
    }))
}

async fn read_campaign_totals(
    connection: &mut AnyConnection,
    engine: Engine,
    id: CampaignId,
) -> sqlx::Result<(CampaignCounts, BTreeMap<Box<str>, u64>)> {
    let part_rows = sqlx::query(GET_PARTS.text(engine))
        .bind(id.0.to_vec())
        .fetch_all(&mut *connection)
        .await?;
    let (mut counts, reasons) = read_delivery_counts(connection, engine, id).await?;
    for p in &part_rows {
        counts.scanned += row::number::<u64>(p, 9)?;
        counts.devices += row::number::<u64>(p, 10)?;
    }
    Ok((counts, reasons))
}

async fn read_delivery_counts(
    connection: &mut AnyConnection,
    engine: Engine,
    id: CampaignId,
) -> sqlx::Result<(CampaignCounts, BTreeMap<Box<str>, u64>)> {
    let rows = sqlx::query(GET_COUNTS.text(engine))
        .bind(id.0.to_vec())
        .fetch_all(connection)
        .await?;
    let mut counts = CampaignCounts::default();
    let mut reasons = BTreeMap::new();
    for item in &rows {
        let status: Status = row::number(item, 0)?;
        let reason_text: &str = item.try_get(1)?;
        let count: u64 = row::number(item, 2)?;
        match status {
            Status::Accepted => counts.accepted += count,
            Status::Failed => counts.failed += count,
            _ => counts.stopped += count,
        }
        if !reason_text.is_empty() {
            *reasons.entry(Box::from(reason_text)).or_default() += count;
        }
    }
    Ok((counts, reasons))
}
