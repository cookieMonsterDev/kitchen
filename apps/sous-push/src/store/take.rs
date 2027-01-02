//! Work that waits in the tables, and work that goes back there.

use std::sync::Arc;

use serde::Deserialize;
use sqlx::{AnyConnection, Row, any::AnyRow};
use tracing::error;

use super::{
    DueWait, Queue, Store, StoreError,
    engine::Engine,
    finish::read_campaign_id,
    row,
    rows::{DeliveryId, MAX_ROWS, Rows},
    sql::{self, Sql},
    unclaimed::{Claim, Unclaimed},
    unreadable::{Expired, Unreadable},
};
use crate::{
    message::{InCampaign, Message, Options, Positions, Recipient},
    model::{Lane, MessageId, Millis, NodeId, ReplaceId, now},
    reason::Reason,
    story::{Entry, Story},
    telemetry::{CommitKind, QueueKind},
};

/// When something is due next in each table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NextDue {
    pub urgent_messages: Option<Millis>,
    pub messages: Option<Millis>,
    pub campaign_messages: Option<Millis>,
    pub urgent_waiting: Option<Millis>,
    pub waiting: Option<Millis>,
    pub campaign_waiting: Option<Millis>,
    pub chores: Option<Millis>,
    /// The first end of the lease of a node, which can be this one.
    pub lease_until: Option<Millis>,
    /// The earliest active campaign part that is due.
    pub campaigns: Option<Millis>,
}

/// What this node held and gives back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// Messages of which nothing was sent yet, or only some recipients.
    pub messages: Vec<MessageId>,
    /// Rows in `waiting`.
    pub waits: Vec<DeliveryId>,
}

impl Held {
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty() && self.waits.is_empty()
    }
}

/// The rows of one table and lane that wait without a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueState {
    pub queue: QueueKind,
    pub lane: Lane,
    pub size: u64,
    pub oldest_due: Option<Millis>,
}

impl Store {
    pub async fn next_due(&self) -> Result<NextDue, StoreError> {
        let query = sqlx::query(self.text(sql::NEXT_DUE));
        let read = self.read(async move |connection| query.fetch_one(connection).await);
        let due = read.await?;
        let at = |column| row::optional_number(&due, column);
        Ok(NextDue {
            urgent_messages: at(0)?,
            messages: at(1)?,
            campaign_messages: at(2)?,
            urgent_waiting: at(3)?,
            waiting: at(4)?,
            campaign_waiting: at(5)?,
            chores: at(6)?,
            lease_until: at(7)?,
            campaigns: at(8)?,
        })
    }

    /// Takes messages that are due, for this node under the number `node`, or none when it lost that
    /// lease. Those that waited for room have the reason in their story. One that cannot be read is put
    /// off, and ends when it expires.
    pub async fn take_messages(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<Message>, StoreError> {
        let write = self.writer.run_as(
            Queue::of_take(lane),
            CommitKind::Take,
            |(messages, ..): &(Vec<Message>, _, Claim)| messages.len(),
            |(.., claim)| claim.released(),
            self.taking(node, lane, limit),
            |taking, connection| Box::pin(taking.messages(connection)),
        );
        let (messages, expired, claim) = write.await?;
        self.finish_take(node, lane, expired, claim).await;
        Ok(messages)
    }

    /// The same for deliveries whose wait is over. A row whose message is gone is deleted.
    pub async fn take_waiting(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<DueWait>, StoreError> {
        let write = self.writer.run_as(
            Queue::of_take(lane),
            CommitKind::Take,
            |(waits, ..): &(Vec<DueWait>, _, Claim)| waits.len(),
            |(.., claim)| claim.released(),
            self.taking(node, lane, limit),
            |taking, connection| Box::pin(taking.waits(connection)),
        );
        let (waits, expired, claim) = write.await?;
        self.finish_take(node, lane, expired, claim).await;
        Ok(waits)
    }

    fn taking(&self, node: NodeId, lane: Lane, limit: u32) -> Taking {
        Taking {
            engine: self.engine,
            node,
            lane,
            limit,
            unclaimed: self.unclaimed.clone(),
        }
    }

    /// Gives back what this node had under the number `node` and did not send. It is due at once, with
    /// this reason in its story. Tries again until that is stored or the lease is lost. Only rows that
    /// can never be released stay with the node.
    pub async fn release(
        &self,
        node: NodeId,
        held: Held,
        reason: Reason,
    ) -> Result<(), StoreError> {
        for messages in held.messages.chunks(MAX_ROWS) {
            let release = Release::new(self.engine, sql::RELEASE, node, reason);
            let rows = |ids: &[MessageId]| Rows::of(ids.iter().map(|id| id.hex()));
            self.release_all(release, messages, rows, |id| *id).await?;
        }
        for waits in held.waits.chunks(MAX_ROWS) {
            let release = Release::new(self.engine, sql::RELEASE_WAITS, node, reason);
            let rows = |waits: &[DeliveryId]| Rows::of_waits(waits);
            self.release_all(release, waits, rows, |(id, ..)| *id)
                .await?;
        }
        Ok(())
    }

    async fn release_all<T: Clone>(
        &self,
        release: Release,
        items: &[T],
        rows: impl Fn(&[T]) -> Rows,
        id: impl Fn(&T) -> MessageId,
    ) -> Result<(), StoreError> {
        let release = Arc::new(release);
        let write = async |part: Arc<[T]>| {
            let ids = Arc::new(rows(&part));
            let released = self.insist(release.lease, |is_repeated| {
                let input = (Arc::clone(&release), Arc::clone(&ids), is_repeated);
                self.writer.run(
                    Queue::Other,
                    input,
                    |(release, ids, is_repeated), connection| {
                        Box::pin(release.run(connection, ids, *is_repeated))
                    },
                )
            });
            released.await.map(|_| Vec::new())
        };
        let skip = |item: &T, error: &StoreError| {
            let message_id = id(item);
            error!(%message_id, %error, "a message cannot be given back, so this node keeps it");
        };
        self.write_in_parts(items.to_vec(), write, skip).await?;
        Ok(())
    }

    /// Releases the rows that have the lease of this node, but that no part of it may know.
    pub(super) async fn release_unclaimed(&self) -> Result<(), StoreError> {
        let node = self.lease.node();
        for lane in Lane::ALL {
            self.take_messages(node, *lane, 0).await?;
            self.take_waiting(node, *lane, 0).await?;
        }
        let ids = self.unclaimed.accepted();
        for ids in ids.chunks(MAX_ROWS) {
            let text = self.text(sql::RELEASE_ACCEPTED);
            let input = (Rows::of(ids.iter().map(|id| id.hex())), node);
            let write = self
                .writer
                .run(Queue::Other, input, move |(ids, node), connection| {
                    let query = sqlx::query(text).bind(ids.text()).bind(now()).bind(*node);
                    Box::pin(async move {
                        let released = query.fetch_all(connection).await?;
                        released.iter().map(|row| row::message_id(row, 0)).collect()
                    })
                });
            let released: Vec<MessageId> = write.await?;
            self.unclaimed.released(&released);
        }
        Ok(())
    }

    /// The size of the queues, from their indexes. For metrics.
    pub async fn queues(&self) -> Result<Vec<QueueState>, StoreError> {
        const KINDS: [QueueKind; 3] = [
            QueueKind::OpenMessages,
            QueueKind::Waiting,
            QueueKind::Events,
        ];
        let query = sqlx::query(self.text(sql::QUEUES));
        let read = self.read(async |connection| query.fetch_all(connection).await);
        let rows = read.await?;
        let empty = KINDS.into_iter().flat_map(|queue| {
            Lane::ALL.iter().map(move |lane| QueueState {
                queue,
                lane: *lane,
                size: 0,
                oldest_due: None,
            })
        });
        let mut states: Vec<_> = empty.collect();
        for row in &rows {
            // No node of this version takes from a lane that it does not know.
            let Ok(lane) = row::number::<Lane>(row, 1) else {
                continue;
            };
            let table: usize = row::number(row, 0)?;
            let is_same =
                |state: &&mut QueueState| state.queue == KINDS[table] && state.lane == lane;
            if let Some(state) = states.iter_mut().find(is_same) {
                state.size = row::number(row, 2)?;
                state.oldest_due = row::optional_number(row, 3)?;
            }
        }
        Ok(states)
    }
}

/// Gives back rows that have a lease. They are due at once.
pub(super) struct Release {
    text: &'static str,
    lease: NodeId,
    due_at: Millis,
    /// For the story, which events do not have.
    entry: Option<String>,
}

impl Release {
    /// `sql` is [`sql::RELEASE`] or [`sql::RELEASE_WAITS`].
    pub fn new(engine: Engine, sql: Sql, lease: NodeId, reason: Reason) -> Self {
        let due_at = now();
        Self {
            text: sql.text(engine),
            lease,
            due_at,
            entry: Some(Entry::waiting(due_at, reason, None).compact()),
        }
    }

    pub fn of_events(engine: Engine, lease: NodeId) -> Self {
        Self {
            text: sql::RELEASE_EVENTS.text(engine),
            lease,
            due_at: now(),
            entry: None,
        }
    }

    pub fn lease(&self) -> NodeId {
        self.lease
    }

    /// Returns the number of rows that had the lease.
    pub async fn run(
        &self,
        connection: &mut AnyConnection,
        ids: &Rows,
        is_repeated: bool,
    ) -> sqlx::Result<u64> {
        let mut query = sqlx::query(self.text)
            .bind(ids.text())
            .bind(self.due_at)
            .bind(self.lease);
        if let Some(entry) = &self.entry {
            query = query.bind(&**entry).bind(i64::from(is_repeated));
        }
        Ok(query.execute(connection).await?.rows_affected())
    }
}

/// Takes rows that are due. Before that, it settles the rows of the same kind that were taken for
/// nobody. As the takes of a lane follow each other, a row is never released after it was taken again.
struct Taking {
    engine: Engine,
    node: NodeId,
    lane: Lane,
    limit: u32,
    unclaimed: Unclaimed,
}

impl Taking {
    async fn messages(
        &self,
        connection: &mut AnyConnection,
    ) -> sqlx::Result<(Vec<Message>, Vec<Expired>, Claim)> {
        let mut claim = self.unclaimed.taken_messages(self.lane);
        let old = claim.old.messages.iter().map(|id| id.hex());
        self.release(connection, Rows::of(old), sql::LOCK, sql::RELEASE)
            .await?;
        let sql = match self.lane {
            Lane::Urgent => sql::TAKE_URGENT_MESSAGES,
            Lane::Direct => sql::TAKE_DIRECT_MESSAGES,
            Lane::Campaign => sql::TAKE_CAMPAIGN_MESSAGES,
        };
        let rows = self.take(connection, sql).await?;
        let mut messages = Vec::with_capacity(rows.len());
        // The others must not wait because of them.
        let mut unreadable = Unreadable::new();
        for row in &rows {
            let id = row::message_id(row, 0)?;
            match row::read(|| read_message(row, id, self.lane)) {
                Ok(message) => messages.push(message),
                Err(error) => unreadable.add_message(row, id, &error),
            }
        }
        let expired = unreadable
            .put_off(connection, self.engine, self.node)
            .await?;
        let ids = messages.iter().map(|message| message.id);
        claim.rows.messages.extend(ids);
        claim.rows.add(&expired);
        Ok((messages, expired, claim))
    }

    async fn waits(
        &self,
        connection: &mut AnyConnection,
    ) -> sqlx::Result<(Vec<DueWait>, Vec<Expired>, Claim)> {
        let mut claim = self.unclaimed.taken_waits(self.lane);
        let old = Rows::of_waits(&claim.old.waits);
        self.release(connection, old, sql::LOCK_WAITS, sql::RELEASE_WAITS)
            .await?;
        let sql = match self.lane {
            Lane::Urgent => sql::TAKE_URGENT_WAITING,
            Lane::Direct => sql::TAKE_DIRECT_WAITING,
            Lane::Campaign => sql::TAKE_CAMPAIGN_WAITING,
        };
        let rows = self.take(connection, sql).await?;
        let mut waits = Vec::with_capacity(rows.len());
        let mut orphans = Vec::new();
        let mut unreadable = Unreadable::new();
        for row in &rows {
            let id = (
                row::message_id(row, 0)?,
                row::text(row, 1)?,
                row::text(row, 2)?,
            );
            match row::read(|| read_wait(row, &id, self.lane)) {
                Ok(Some(wait)) => waits.push(wait),
                Ok(None) => orphans.push(id),
                Err(error) => unreadable.add_wait(row, id, &error),
            }
        }
        let expired = unreadable
            .put_off(connection, self.engine, self.node)
            .await?;
        if !orphans.is_empty() {
            let query = sqlx::query(sql::END_WAITS.text(self.engine));
            let query = query.bind(Rows::of_waits(&orphans).text().to_owned());
            query.bind(self.node).fetch_all(connection).await?;
        }
        let ids = waits.iter().map(
            |DueWait {
                 message,
                 user,
                 device,
                 ..
             }| { (message.id, user.clone(), device.clone()) },
        );
        claim.rows.waits.extend(ids);
        claim.rows.add(&expired);
        Ok((waits, expired, claim))
    }

    async fn take(&self, connection: &mut AnyConnection, sql: Sql) -> sqlx::Result<Vec<AnyRow>> {
        if self.limit == 0 {
            return Ok(Vec::new());
        }
        let query = sqlx::query(sql.text(self.engine))
            .bind(self.node)
            .bind(now())
            .bind(i64::from(self.limit));
        query.fetch_all(connection).await
    }

    /// Releases those of these rows that this node holds.
    async fn release(
        &self,
        connection: &mut AnyConnection,
        ids: Rows,
        lock: Sql,
        release: Sql,
    ) -> sqlx::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        // The transaction that took them may still be on its way. After this, it has ended.
        let query = sqlx::query(lock.text(self.engine)).bind(ids.text());
        query.bind(self.node).fetch_all(&mut *connection).await?;
        let release = Release::new(self.engine, release, self.node, Reason::ServerBusy);
        release.run(connection, &ids, false).await?;
        Ok(())
    }
}

fn read_message(row: &AnyRow, id: MessageId, lane: Lane) -> sqlx::Result<Message> {
    let options: Option<Options> = row::optional_text(row, 11)?
        .map(|text| row::from_json(&text, 11))
        .transpose()?;
    let campaign_id = read_campaign_id(row.try_get(12)?, 12)?;
    let campaign = campaign_id.map(|cid| InCampaign {
        id: cid,
        part: options.as_ref().and_then(|o| o.part).unwrap_or(0),
        batch: options.as_ref().and_then(|o| o.batch).unwrap_or(0),
    });
    let done = Positions::parse(row.try_get(13)?);
    Ok(Message {
        id,
        app: row.try_get::<&str, _>(1)?.into(),
        lane,
        recipients: row::json(row, 2)?,
        category: row::optional_text(row, 3)?,
        urgency: row::number(row, 4)?,
        expires_at: row::number(row, 5)?,
        content: row::json(row, 6)?,
        replace_id: read_replace_id(row.try_get(7)?)?,
        is_partial: row::number::<i64>(row, 8)? == 1,
        story: row::story(row, 9, id),
        traceparent: row::optional_text(row, 10)?,
        campaign,
        options: options.map(Box::new),
        done,
    })
}

/// What a wait needs of its message, with the content as text.
#[derive(Deserialize)]
pub struct OfMessage {
    pub app: Box<str>,
    category: Option<Box<str>>,
    urgency: i64,
    pub expires_at: Millis,
    content: Box<str>,
    replace_id: Option<Box<str>>,
    traceparent: Option<Box<str>>,
    #[serde(default)]
    options: Option<Box<str>>,
    #[serde(default)]
    campaign_id: Option<Box<str>>,
}

/// `None` when the message is gone.
pub(super) fn read_wait(
    row: &AnyRow,
    (id, user, device): &DeliveryId,
    lane: Lane,
) -> sqlx::Result<Option<DueWait>> {
    if row.try_get::<Option<&str>, _>(5)?.is_none() {
        return Ok(None);
    }
    let of_message: OfMessage = row::json(row, 5)?;
    let options: Option<Options> = of_message
        .options
        .as_deref()
        .map(|text| row::from_json(text, 5))
        .transpose()?;
    let campaign_id = read_campaign_id(of_message.campaign_id.as_deref(), 5)?;
    let campaign = campaign_id.map(|cid| InCampaign {
        id: cid,
        part: options.as_ref().and_then(|o| o.part).unwrap_or(0),
        batch: options.as_ref().and_then(|o| o.batch).unwrap_or(0),
    });
    let recipient = Recipient {
        user: user.clone(),
        device: (!device.is_empty()).then(|| device.clone()),
    };
    let message = Message {
        id: *id,
        app: (&*of_message.app).into(),
        lane,
        urgency: of_message.urgency.try_into().map_err(row::wrong(5))?,
        category: of_message.category,
        replace_id: read_replace_id(of_message.replace_id.as_deref())?,
        expires_at: of_message.expires_at,
        recipients: vec![recipient],
        content: row::from_json(&of_message.content, 5)?,
        is_partial: false,
        story: Story::default(),
        traceparent: of_message.traceparent,
        campaign,
        options: options.map(Box::new),
        done: Positions::default(),
    };
    Ok(Some(DueWait {
        message: Arc::new(message),
        user: user.clone(),
        device: device.clone(),
        provider: row::optional_number(row, 6)?,
        tries: row::number(row, 3)?,
        story: row::story(row, 4, *id),
    }))
}

/// SQLite gives the digits of `NULL` as an empty text.
fn read_replace_id(digits: Option<&str>) -> sqlx::Result<Option<ReplaceId>> {
    let digits = digits.filter(|digits| !digits.is_empty());
    let id = digits.map(|digits| MessageId::from_hex(digits).map(|id| ReplaceId(id.0)));
    id.transpose().map_err(row::wrong(7))
}
