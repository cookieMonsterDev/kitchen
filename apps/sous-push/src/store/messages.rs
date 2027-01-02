//! Reads messages, which are in `open_messages` and `waiting` until they are finished, and in
//! `messages` afterwards.

use std::cmp::Reverse;

use sqlx::{
    Any, Connection, Row,
    any::{AnyArguments, AnyRow},
    query::Query,
};
use tracing::error;

use super::{Store, StoreError, row, rows::to_json, sql::Sql};
use crate::{
    message::{Counts, Recipient},
    model::{AppName, MessageId, Millis, ProviderKind, Status, Urgency},
    reason::StoredReason,
    story::Story,
};

/// How many rows of a table one page of the list looks at, when few of them match.
const MAX_MESSAGES: i64 = 50_000;
/// Their rows are larger, and the search for a user reads the recipients of each.
const MAX_OPEN_MESSAGES: i64 = 5_000;

/// A part of a list. `after` is the last element of the page before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<C> {
    pub limit: u32,
    pub after: Option<C>,
}

/// User and device. The device is empty for a user without one.
pub type DeliveryCursor = (Box<str>, Box<str>);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageFilter {
    pub status: Option<Status>,
    pub category: Option<Box<str>>,
    pub user: Option<Box<str>>,
    /// The time of the request, from here and before there.
    pub from: Option<Millis>,
    pub to: Option<Millis>,
}

/// A message without its deliveries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageSummary {
    pub id: MessageId,
    /// [`Status::Queued`], [`Status::Waiting`] or [`Status::Sending`] until it is finished.
    pub status: Status,
    /// `None` until it is finished. Its deliveries tell why it waits.
    pub reason: Option<StoredReason>,
    pub urgency: Urgency,
    pub category: Option<Box<str>>,
    pub recipients: u32,
    pub counts: Counts,
    pub finished_at: Option<Millis>,
}

/// A page can have fewer messages than its limit, or none, and still have a next one, because the
/// search ends after a number of rows.
#[derive(Debug, Default)]
pub struct MessagePage {
    pub messages: Vec<MessageSummary>,
    /// Goes into `after` of the next page.
    pub next: Option<MessageId>,
}

#[derive(Debug)]
pub struct MessageRecord {
    pub summary: MessageSummary,
    pub story: Story,
    /// Those that ended or wait, in the order of users and devices.
    pub deliveries: Vec<DeliveryRecord>,
    pub next_deliveries: Option<DeliveryCursor>,
}

/// A delivery that has ended, or one that waits.
#[derive(Debug)]
pub struct DeliveryRecord {
    pub user: Box<str>,
    pub device: Option<Box<str>>,
    pub provider: Option<ProviderKind>,
    pub status: Status,
    pub reason: Option<StoredReason>,
    pub tries: u32,
    /// `None` while it waits.
    pub finished_at: Option<Millis>,
    pub took: Option<u32>,
    pub delivered_at: Option<Millis>,
    pub opened_at: Option<Millis>,
    pub read_at: Option<Millis>,
    pub story: Story,
}

/// What is known about one user and one message.
#[derive(Debug)]
pub struct WhyRecord {
    pub message: MessageSummary,
    /// The story of the message.
    pub story: Story,
    /// Whether the message names the user. After it is finished, only its deliveries tell that.
    pub is_recipient: bool,
    pub deliveries: Vec<DeliveryRecord>,
}

/// Reads finished and open messages. The last column has the recipients of an open one, whose status is
/// 100 for [`Status::Queued`], 101 for [`Status::Waiting`] and 102 for [`Status::Sending`].
macro_rules! messages {
    ($id:literal, $finished:expr, $open:expr) => {
        concat!(
            "
        SELECT * FROM (SELECT ",
            $id,
            ", status, reason, urgency, category, recipients, accepted, failed, stopped, finished_at,
                story, CAST(NULL AS TEXT)
            FROM messages m WHERE ",
            $finished,
            ") finished
        UNION ALL
        SELECT * FROM (SELECT ",
            $id,
            ", status, CAST(NULL AS TEXT), urgency, category, recipient_count, accepted, failed, stopped,
                CAST(NULL AS BIGINT), story, recipients
            FROM (SELECT *, CASE WHEN lease IS NOT NULL OR (SELECT 1 FROM waiting w
                        WHERE w.message_id = o.id AND w.lease IS NOT NULL LIMIT 1) = 1 THEN 102
                    WHEN due_at IS NOT NULL THEN 100 ELSE 101 END AS status
                FROM open_messages o) m
            WHERE ",
            $open,
            ") open"
        )
    };
}

/// `$1`: the message, `$2`: its app.
macro_rules! message {
    ($id:literal) => {
        messages!(
            $id,
            "id = $1 AND app = $2",
            "id = $1 AND app = $2 AND campaign_id IS NULL"
        )
    };
}

pub(super) const MESSAGE: Sql = Sql {
    sqlite: message!("lower(hex(id))"),
    postgres: message!("encode(id, 'hex')"),
};

/// `$1` and `$2`: the first message, and the end, `$3`: the app, `$4`: a status, `$5`: a category, `$6`:
/// a user, `$7`: the limit, `$8`: how a recipient with this user begins. Each table gives as many as the
/// limit, newest first.
macro_rules! listed {
    ($extra:expr, $names_user:expr) => {
        concat!(
            "id >= $1 AND id < $2 AND app = $3",
            $extra,
            " AND (CAST($4 AS BIGINT) IS NULL OR status = $4)
                AND (CAST($5 AS TEXT) IS NULL OR category = $5)
                AND (CAST($6 AS TEXT) IS NULL OR ",
            $names_user,
            ")
            ORDER BY m.id DESC LIMIT $7"
        )
    };
}

macro_rules! list {
    ($id:literal, $find_text:literal) => {
        messages!(
            $id,
            listed!(
                "",
                "(SELECT 1 FROM deliveries d WHERE d.message_id = m.id AND d.user_id = $6 LIMIT 1) = 1"
            ),
            listed!(
                " AND campaign_id IS NULL",
                concat!($find_text, "(m.recipients, $8) > 0")
            )
        )
    };
}

pub(super) const LIST: Sql = Sql {
    sqlite: list!("lower(hex(id))", "instr"),
    postgres: list!("encode(id, 'hex')", "strpos"),
};

/// `$1` and `$2`: the first message, and the end, `$3` and `$4`: how many finished and open messages to
/// skip. The answer has the next one of each, seen from the end.
pub(super) const FIND_LIST_END: Sql = Sql {
    sqlite: "
        SELECT (SELECT lower(hex(id)) FROM messages WHERE id >= $1 AND id < $2
                ORDER BY id DESC LIMIT 1 OFFSET $3),
            (SELECT lower(hex(id)) FROM open_messages WHERE id >= $1 AND id < $2
                AND campaign_id IS NULL ORDER BY id DESC LIMIT 1 OFFSET $4)",
    postgres: "
        SELECT (SELECT encode(id, 'hex') FROM messages WHERE id >= $1 AND id < $2
                ORDER BY id DESC LIMIT 1 OFFSET $3),
            (SELECT encode(id, 'hex') FROM open_messages WHERE id >= $1 AND id < $2
                AND campaign_id IS NULL ORDER BY id DESC LIMIT 1 OFFSET $4)",
};

/// `$1`: the message, and more for the condition. Those that ended, and those that wait, with a status
/// as in [`messages!`].
macro_rules! deliveries {
    ($condition:literal, $limit:literal) => {
        Sql::same(concat!(
            "
        SELECT * FROM (SELECT user_id, device_id, provider, status, reason, tries, finished_at, took,
                delivered_at, opened_at, read_at, story
            FROM deliveries WHERE message_id = $1 AND ",
            $condition,
            " ORDER BY user_id, device_id",
            $limit,
            ") ended
        UNION ALL
        SELECT * FROM (SELECT user_id, device_id, provider,
                CASE WHEN lease IS NULL THEN 101 ELSE 102 END, reason, tries, CAST(NULL AS BIGINT),
                CAST(NULL AS BIGINT), CAST(NULL AS BIGINT), CAST(NULL AS BIGINT), CAST(NULL AS BIGINT),
                story
            FROM waiting WHERE message_id = $1 AND ",
            $condition,
            " ORDER BY user_id, device_id",
            $limit,
            ") waiting
        ORDER BY 1, 2",
            $limit
        ))
    };
}

/// `$2` and `$3`: user and device of the last one of the page before, `$4`: the limit.
pub(super) const DELIVERIES: Sql = deliveries!("(user_id, device_id) > ($2, $3)", " LIMIT $4");

/// `$2`: the user.
pub(super) const USER_DELIVERIES: Sql = deliveries!("user_id = $2", "");

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Reader, MESSAGE),
    (super::sql::PlanKind::Reader, LIST),
    (super::sql::PlanKind::Reader, FIND_LIST_END),
    (super::sql::PlanKind::Reader, DELIVERIES),
    (super::sql::PlanKind::Reader, USER_DELIVERIES),
];

fn read_summary(row: &AnyRow) -> sqlx::Result<MessageSummary> {
    Ok(MessageSummary {
        id: row::message_id(row, 0)?,
        status: row::number(row, 1)?,
        reason: row::reason(row, 2)?,
        urgency: row::number(row, 3)?,
        category: row::optional_text(row, 4)?,
        recipients: row::number(row, 5)?,
        counts: Counts {
            accepted: row::number(row, 6)?,
            failed: row::number(row, 7)?,
            stopped: row::number(row, 8)?,
        },
        finished_at: row.try_get(9)?,
    })
}

fn read_delivery(row: &AnyRow, id: MessageId) -> sqlx::Result<DeliveryRecord> {
    Ok(DeliveryRecord {
        user: row::text(row, 0)?,
        device: Some(row::text(row, 1)?).filter(|device| !device.is_empty()),
        provider: row::optional_number(row, 2)?,
        status: row::number(row, 3)?,
        reason: row::reason(row, 4)?,
        tries: row::number(row, 5)?,
        finished_at: row.try_get(6)?,
        took: row::optional_number(row, 7)?,
        delivered_at: row.try_get(8)?,
        opened_at: row.try_get(9)?,
        read_at: row.try_get(10)?,
        story: row::story(row, 11, id),
    })
}

impl Store {
    /// A message with a page of its deliveries.
    pub async fn message(
        &self,
        app: &AppName,
        id: MessageId,
        deliveries: Page<DeliveryCursor>,
    ) -> Result<Option<MessageRecord>, StoreError> {
        let (user, device) = deliveries.after.unwrap_or_default();
        let find = sqlx::query(self.text(DELIVERIES))
            .bind(id.0.to_vec())
            .bind(&*user)
            .bind(&*device)
            .bind(i64::from(deliveries.limit) + 1);
        let Some((message, mut rows)) = self.message_with(app, id, find).await? else {
            return Ok(None);
        };
        let has_more = rows.len() > deliveries.limit as usize;
        rows.truncate(deliveries.limit as usize);
        let last = rows.last().filter(|_| has_more);
        let next = last.map(|last| (last.user.clone(), last.device.clone().unwrap_or_default()));
        Ok(Some(MessageRecord {
            summary: read_summary(&message)?,
            story: row::story(&message, 10, id),
            deliveries: rows,
            next_deliveries: next,
        }))
    }

    /// Messages, newest first.
    pub async fn messages(
        &self,
        app: &AppName,
        filter: &MessageFilter,
        page: Page<MessageId>,
    ) -> Result<MessagePage, StoreError> {
        let first = MessageId::first_at(filter.from.unwrap_or_default());
        let end = filter.to.map(MessageId::first_at);
        let end = end.into_iter().chain(page.after).min();
        let end = end.unwrap_or(MessageId([0xff; 16])).0.to_vec();
        let find_end = sqlx::query(self.text(FIND_LIST_END))
            .bind(first.0.to_vec())
            .bind(&end)
            .bind(MAX_MESSAGES)
            .bind(MAX_OPEN_MESSAGES);
        // Quotes in names are escaped, so `["` is only at the start of a recipient. JSON functions would
        // fail for all messages when the recipients of one are damaged.
        let user = filter.user.as_deref();
        let recipient = user.map(|user| format!("[{}", to_json(user)));
        let list = self.text(LIST);
        let messages = self.read(async |connection| {
            let row = find_end.fetch_one(&mut *connection).await?;
            let ends = [
                row::optional_message_id(&row, 0)?,
                row::optional_message_id(&row, 1)?,
            ];
            // It can be a message of another app, whose ID must not get into the cursor.
            let list_end = ends.into_iter().flatten().max();
            let list_end = list_end.map(|id| MessageId::first_at(id.created_at()));
            let rows = sqlx::query(list)
                .bind(list_end.unwrap_or(first).0.to_vec())
                .bind(&end)
                .bind(&**app)
                .bind(filter.status.map(Status::number))
                .bind(filter.category.as_deref())
                .bind(user)
                .bind(i64::from(page.limit) + 1)
                .bind(recipient)
                .fetch_all(connection)
                .await?;
            let messages = rows.iter().map(|row| {
                let id = row::message_id(row, 0)?;
                let skip = |error| {
                    error!(message_id = %id, %error, "cannot read a message, so it is not listed");
                };
                Ok((id, read_summary(row).map_err(skip).ok()))
            });
            Ok((messages.collect::<sqlx::Result<Vec<_>>>()?, list_end))
        });
        let (mut messages, list_end) = messages.await?;
        messages.sort_unstable_by_key(|(id, _)| Reverse(*id));
        let has_more = messages.len() > page.limit as usize;
        messages.truncate(page.limit as usize);
        let last = messages.last().map(|(id, _)| *id);
        let next = if has_more { last } else { list_end };
        let messages = messages.into_iter().filter_map(|(_, message)| message);
        let messages = messages.collect();
        Ok(MessagePage { messages, next })
    }

    /// `None` when the message is not known, or not any more.
    pub async fn why(
        &self,
        app: &AppName,
        id: MessageId,
        user: &str,
    ) -> Result<Option<WhyRecord>, StoreError> {
        let find = sqlx::query(self.text(USER_DELIVERIES))
            .bind(id.0.to_vec())
            .bind(user);
        let Some((message, deliveries)) = self.message_with(app, id, find).await? else {
            return Ok(None);
        };
        let is_open = message.try_get::<Option<&str>, _>(11)?.is_some();
        let is_recipient = !deliveries.is_empty()
            || is_open && {
                let recipients: Vec<Recipient> = row::json(&message, 11)?;
                recipients.iter().any(|recipient| *recipient.user == *user)
            };
        Ok(Some(WhyRecord {
            message: read_summary(&message)?,
            story: row::story(&message, 10, id),
            is_recipient,
            deliveries,
        }))
    }

    /// Reads the row of a message and some of its deliveries at the same moment, because it can end
    /// meanwhile.
    async fn message_with(
        &self,
        app: &AppName,
        id: MessageId,
        find_deliveries: Query<'_, Any, AnyArguments>,
    ) -> Result<Option<(AnyRow, Vec<DeliveryRecord>)>, StoreError> {
        let begin = self.engine.begin_read();
        let find = sqlx::query(self.text(MESSAGE))
            .bind(id.0.to_vec())
            .bind(&**app);
        let read = self.read(async |connection| {
            let mut moment = connection.begin_with(begin).await?;
            let message = find.fetch_optional(&mut *moment).await?;
            let deliveries = find_deliveries.fetch_all(&mut *moment).await?;
            moment.commit().await?;
            let deliveries = deliveries.iter().map(|row| read_delivery(row, id));
            Ok((message, deliveries.collect::<sqlx::Result<_>>()?))
        });
        let (message, deliveries) = read.await?;
        Ok(message.map(|message| (message, deliveries)))
    }
}
