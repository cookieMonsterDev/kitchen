//! Counts the ends of deliveries, and finishes the messages of which nothing is left. The parts of a
//! transaction that [`super::record`] and [`super::stop`] share.

use std::{borrow::Cow, collections::BTreeMap};

use sqlx::{AnyConnection, Row, any::AnyRow};

use super::{engine::Engine, row, rows::Rows, sql};
use crate::{
    message::{Counts, Ended, end_of},
    model::{Hex, Lane, MessageId, Millis, NodeId, ReplaceId, Status, Urgency},
    reason::{Reason, StoredReason},
    story::Story,
    webhooks::{Event, EventBuilder, MessageEnded},
};

/// How the row of an open message changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
}

/// A message of which nothing is left, as its row tells.
pub struct Complete {
    pub id: MessageId,
    app: Box<str>,
    lane: Lane,
    category: Option<Box<str>>,
    urgency: i64,
    recipients: u32,
    counts: Counts,
    unlisted: Option<(Status, Reason)>,
    story: Story,
    traceparent: Option<Box<str>>,
}

/// What completes in a transaction.
#[derive(Default)]
pub struct Completed {
    pub history: Rows,
    pub events: Vec<Event>,
    /// Of the last one.
    pub status: Option<Status>,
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

/// Changes the rows of messages, and returns those that are complete. Fails when one is gone, or when
/// `node` lost its lease.
pub async fn count(
    connection: &mut AnyConnection,
    engine: Engine,
    changes: &BTreeMap<MessageId, Change>,
    node: Option<NodeId>,
) -> sqlx::Result<Vec<Complete>> {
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
        )
    }));
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let query = sqlx::query(sql::COUNT_RESULTS.text(engine))
        .bind(rows.text())
        .bind(node);
    let messages = query.fetch_all(connection).await?;
    row::expect(messages.len() as u64, rows.count())?;
    let mut complete = Vec::new();
    for message in &messages {
        if message.try_get::<i64, _>(1)? == 0 {
            continue;
        }
        let id = row::message_id(message, 0)?;
        complete.push(Complete {
            id,
            app: row::text(message, 2)?,
            lane: row::number(message, 3).unwrap_or(Lane::Direct),
            category: row::optional_text(message, 4)?,
            // Finished messages must stay readable for this version.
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
        });
    }
    Ok(complete)
}

/// Reads a status, and the reason in the next column. `None` when only a newer version knows the status.
fn read_end(row: &AnyRow, column: usize) -> Option<(Status, Option<Reason>)> {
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

/// Finishes complete messages, after the results of their last deliveries are stored.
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
    let ids = Rows::of(messages.iter().map(|message| message.id.hex()));
    let query = sqlx::query(sql::ENDS.text(engine)).bind(ids.text());
    let mut ends: BTreeMap<MessageId, Vec<(Status, Option<Reason>)>> = BTreeMap::new();
    for end in &query.fetch_all(&mut *connection).await? {
        let ends = ends.entry(row::message_id(end, 0)?).or_default();
        ends.extend(read_end(end, 1));
    }
    for message in messages {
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
    close(connection, engine, &ids, None).await?;
    Ok(completed)
}
