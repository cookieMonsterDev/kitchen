//! Counts the ends of deliveries, and finishes the messages of which nothing is left. The parts of a
//! transaction that [`super::record`] and [`super::stop`] share.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use sqlx::{AnyConnection, Row, any::AnyRow};

use super::{engine::Engine, fallback, row, rows::Rows, sql};
use crate::{
    message::{Counts, Ended, Options, end_of},
    model::{CampaignId, Hex, Lane, MessageId, Millis, NodeId, ReplaceId, Status, Urgency},
    reason::{Reason, StoredReason},
    story::Story,
    webhooks::{Event, EventBuilder, EventKind, MessageEnded},
};

/// How the row of an open message changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// How many more rows of `waiting` it has.
    pub waiting: i64,
    pub counts: Counts,
    /// Whether nothing is left besides the rows of `waiting`, so that no node needs its lease.
    pub is_done: bool,
    /// Whether the node that counts must have its lease.
    pub is_held: bool,
    /// How deliveries ended that have no row, because their recipients cannot be read or are erased.
    pub unlisted: Option<(Status, Reason)>,
    /// For a campaign batch: compressed position ranges to append to `open_messages.done`.
    pub done_append: Option<String>,
}

/// Result of [`count`]: messages that became complete, plus the `CampaignId` of every updated
/// campaign batch (whether complete or still open).
pub struct Counted {
    pub complete: Vec<Complete>,
    pub campaigns: BTreeMap<MessageId, CampaignId>,
}

/// A message of which nothing is left, as its row tells.
pub struct Complete {
    pub id: MessageId,
    pub campaign_id: Option<CampaignId>,
    app: Box<str>,
    lane: Lane,
    category: Option<Box<str>>,
    urgency: i64,
    recipients: u32,
    counts: Counts,
    unlisted: Option<(Status, Reason)>,
    story: Story,
    traceparent: Option<Box<str>>,
    has_fallback: bool,
    is_confirmation: bool,
}

/// What completes in a transaction.
#[derive(Default)]
pub struct Completed {
    pub history: Rows,
    pub events: Vec<Event>,
    /// Of the last direct message.
    pub status: Option<Status>,
    /// Campaigns that had a batch deleted in this transaction (checked for completion after commit).
    pub campaigns: BTreeSet<CampaignId>,
}

impl Completed {
    /// Adds the row of a message for [`sql::HISTORY`], and its events.
    pub fn add(
        &mut self,
        builder: &EventBuilder,
        message: &MessageEnded<'_>,
        category: Option<&str>,
        urgency: i64,
        story: &Story,
    ) {
        self.history.push(&(
            message.id.hex(),
            message.app,
            category,
            urgency,
            message.status.number(),
            message.reason.map(Reason::code),
            message.recipients,
            message.counts.accepted,
            message.counts.failed,
            message.counts.stopped,
            message.finished_at,
            stored(story),
        ));
        self.events.extend(builder.message_ended(message));
        self.status = Some(message.status);
    }
}

/// The row of a delivery for [`sql::RESULTS`]. With `replace_id`, older messages with this key do not go
/// out any more.
pub fn push_result(
    results: &mut Rows,
    id: MessageId,
    ended: &Ended,
    replace_id: Option<ReplaceId>,
) {
    results.push(&(
        id.hex(),
        &ended.user,
        &ended.device,
        ended.provider.map(|provider| provider.number()),
        ended.status.number(),
        ended.reason.map(Reason::code),
        ended.tries,
        ended.finished_at,
        ended.took,
        &ended.provider_id,
        replace_id.map(|id| Hex::of(&id.0)),
        stored(&ended.story),
    ));
}

/// An empty story is `NULL`.
fn stored(story: &Story) -> Option<&Story> {
    (!story.is_empty()).then_some(story)
}

/// Runs a statement whose only parameter is a batch.
pub async fn insert(
    connection: &mut AnyConnection,
    text: &'static str,
    rows: &Rows,
) -> sqlx::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let query = sqlx::query(text).bind(rows.text());
    row::expect(
        query.execute(connection).await?.rows_affected(),
        rows.count(),
    )
}

/// Deletes messages from the open ones, which must all have this lease.
pub async fn close(
    connection: &mut AnyConnection,
    engine: Engine,
    ids: &Rows,
    lease: Option<NodeId>,
) -> sqlx::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let query = sqlx::query(sql::CLOSE.text(engine))
        .bind(ids.text())
        .bind(lease);
    row::expect(
        query.execute(connection).await?.rows_affected(),
        ids.count(),
    )
}

/// Changes the rows of messages, and returns those that are complete plus which updated rows belong
/// to a campaign. Fails when one is gone, or when `node` lost its lease.
pub async fn count(
    connection: &mut AnyConnection,
    engine: Engine,
    changes: &BTreeMap<MessageId, Change>,
    node: Option<NodeId>,
) -> sqlx::Result<Counted> {
    let rows = Rows::of(changes.iter().map(|(id, change)| {
        let Counts {
            accepted,
            failed,
            stopped,
        } = change.counts;
        let flags = [change.is_done, change.is_held].map(u8::from);
        (
            id.hex(),
            change.waiting,
            accepted,
            failed,
            stopped,
            flags[0],
            flags[1],
            change.done_append.as_deref(),
        )
    }));
    if rows.is_empty() {
        return Ok(Counted {
            complete: Vec::new(),
            campaigns: BTreeMap::new(),
        });
    }
    let query = sqlx::query(sql::COUNT_RESULTS.text(engine))
        .bind(rows.text())
        .bind(node);
    let messages = query.fetch_all(connection).await?;
    row::expect(messages.len() as u64, rows.count())?;
    let mut complete = Vec::new();
    let mut campaigns = BTreeMap::new();
    for message in &messages {
        let id = row::message_id(message, 0)?;
        let campaign_id = read_campaign_id(message.try_get(12)?, 12)?;
        if let Some(cid) = campaign_id {
            campaigns.insert(id, cid);
        }
        if message.try_get::<i64, _>(1)? == 0 {
            continue;
        }
        let options = row::optional_json::<Options>(message, 13).ok().flatten();
        complete.push(Complete {
            id,
            campaign_id,
            app: row::text(message, 2)?,
            lane: row::number(message, 3).unwrap_or(Lane::Direct),
            // Finished messages must stay readable for this version.
            category: row::optional_text(message, 4)?,
            urgency: row::number(message, 5).unwrap_or(Urgency::Normal).number(),
            recipients: row::number(message, 6)?,
            counts: Counts {
                accepted: row::number(message, 7)?,
                failed: row::number(message, 8)?,
                stopped: row::number(message, 9)?,
            },
            unlisted: changes.get(&id).and_then(|change| change.unlisted),
            story: row::story(message, 10, id),
            traceparent: row::optional_text(message, 11)?,
            // Without it, the event only comes later.
            has_fallback: options
                .as_ref()
                .is_some_and(|options| options.fallback_after.is_some()),
            is_confirmation: options
                .as_ref()
                .is_some_and(|options| options.is_confirmation),
        });
    }
    Ok(Counted {
        complete,
        campaigns,
    })
}

/// Reads an optional hex-encoded `CampaignId` (SQLite yields an empty string for `hex(NULL)`).
pub(super) fn read_campaign_id(
    digits: Option<&str>,
    column: usize,
) -> sqlx::Result<Option<CampaignId>> {
    let digits = digits.filter(|digits| !digits.is_empty());
    digits
        .map(CampaignId::from_hex)
        .transpose()
        .map_err(row::wrong(column))
}

/// Reads a status, and the reason in the next column. `None` when only a newer version knows the status.
pub fn read_end(row: &AnyRow, column: usize) -> Option<(Status, Option<Reason>)> {
    let status = row::number(row, column).ok()?;
    let reason = match row::reason(row, column + 1) {
        Ok(Some(StoredReason::Known(reason))) => Some(reason),
        _ => None,
    };
    Some((status, reason))
}

/// Adds the ends that a message only counts, because the deliveries of erased users are gone.
fn add_counted(ends: &mut Vec<(Status, Option<Reason>)>, counts: Counts) {
    let counted = [
        (Status::Accepted, counts.accepted),
        (Status::Failed, counts.failed),
    ];
    for (status, count) in counted {
        if count > 0 && ends.iter().all(|(other, _)| *other != status) {
            ends.push((status, None));
        }
    }
}

/// The deliveries of each message that a transaction knows, for its event.
pub type Deliveries<'a> = BTreeMap<MessageId, Cow<'a, [Ended]>>;

/// Finishes complete messages, after the results of their last deliveries are stored. Campaign
/// batches are deleted from `open_messages` without inserting into `messages` or emitting
/// `message.*` events.
pub async fn complete(
    connection: &mut AnyConnection,
    engine: Engine,
    builder: &EventBuilder,
    messages: Vec<Complete>,
    known: &Deliveries<'_>,
    now: Millis,
) -> sqlx::Result<Completed> {
    let mut completed = Completed::default();
    if messages.is_empty() {
        return Ok(completed);
    }
    let all_ids = Rows::of(messages.iter().map(|message| message.id.hex()));
    let (internal_msgs, direct_msgs): (Vec<_>, Vec<_>) = messages
        .into_iter()
        .partition(|message| message.campaign_id.is_some() || message.is_confirmation);
    for message in internal_msgs {
        if let Some(cid) = message.campaign_id {
            completed.campaigns.insert(cid);
        }
    }
    if !direct_msgs.is_empty() {
        let direct_ids = Rows::of(direct_msgs.iter().map(|message| message.id.hex()));
        let query = sqlx::query(sql::ENDS.text(engine)).bind(direct_ids.text());
        let mut ends: BTreeMap<MessageId, Vec<(Status, Option<Reason>)>> = BTreeMap::new();
        for end in &query.fetch_all(&mut *connection).await? {
            let ends = ends.entry(row::message_id(end, 0)?).or_default();
            ends.extend(read_end(end, 1));
        }
        let with_fallback = direct_msgs.iter().filter(|message| {
            message.has_fallback && builder.wants(&message.app, EventKind::MessageFallback)
        });
        let with_fallback = with_fallback.map(|message| (message.id, &*message.app));
        let with_fallback = with_fallback.collect();
        fallback::hurry(connection, engine, builder, &with_fallback, now).await?;
        for message in direct_msgs {
            let mut ends = ends.remove(&message.id).unwrap_or_default();
            ends.extend(
                message
                    .unlisted
                    .map(|(status, reason)| (status, Some(reason))),
            );
            add_counted(&mut ends, message.counts);
            let (status, reason) = end_of(ends.iter().copied());
            let deliveries = known.get(&message.id).map_or(&[][..], |known| known);
            let last = deliveries.iter().map(|ended| ended.finished_at).max();
            let ended = MessageEnded {
                id: message.id,
                app: &message.app,
                lane: message.lane,
                status,
                reason,
                recipients: message.recipients,
                counts: message.counts,
                finished_at: last.unwrap_or(now),
                deliveries,
                traceparent: message.traceparent.as_deref(),
            };
            let category = message.category.as_deref();
            completed.add(builder, &ended, category, message.urgency, &message.story);
        }
    }
    close(connection, engine, &all_ids, None).await?;
    Ok(completed)
}
