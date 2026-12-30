use std::{collections::BTreeSet, sync::Arc};

use futures_util::future::BoxFuture;
use sqlx::{AnyConnection, Row, any::AnyRow};
use tracing::error;

use super::{
    Page, Queue, Store, StoreError,
    engine::Engine,
    row,
    rows::{Rows, to_json},
    sql::Sql,
};
use crate::{
    model::{EventBatchId, EventBatchStatus, Lane, Millis, NodeId, now},
    webhooks::{EventBatch, EventQueue, EventsEnd, EventsEnded},
};

/// A batch as the API shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventBatchRecord {
    pub id: EventBatchId,
    pub webhook: Box<str>,
    pub lane: Lane,
    pub state: EventBatchState,
    pub tries: u32,
    pub count: u32,
    pub last_error: Option<Box<str>>,
}

/// A page can have fewer batches than its limit, or none, and still have a next one, because it leaves
/// out what this version cannot read.
#[derive(Debug, Default)]
pub struct EventBatchPage {
    pub batches: Vec<EventBatchRecord>,
    /// Goes into `after` of the next page.
    pub next: Option<EventBatchId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventBatchState {
    /// It is tried at this time.
    Waiting(Millis),
    Sending,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventBatchFilter {
    /// Those that belong to the apps of the API key.
    pub webhooks: BTreeSet<Arc<str>>,
    pub status: Option<EventBatchStatus>,
}

/// `$1`: the webhook, `$2`: now, `$3`: the limit. Urgent batches come first. Each lane has a search of
/// its own, because one for all would read every batch that waits for a later time.
#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, INSERT_EVENTS),
    (super::sql::PlanKind::Batch, TAKE_EVENTS),
    (super::sql::PlanKind::Batch, UNDO_TAKE),
    (super::sql::PlanKind::Batch, DELETE_EVENTS),
    (super::sql::PlanKind::Batch, PUT_EVENTS_BACK),
    (super::sql::PlanKind::Batch, REDELIVER),
    (super::sql::PlanKind::Reader, FIND_DUE_EVENTS),
    (super::sql::PlanKind::Reader, LIST_EVENTS),
];
macro_rules! find_due_events {
    ($id:literal) => {
        concat!(
            "
        SELECT ",
            $id,
            " FROM (
            SELECT * FROM (SELECT id, lane, due_at FROM event_batches
                WHERE lease IS NULL AND due_at IS NOT NULL AND webhook = $1 AND lane = 0
                    AND due_at <= $2 ORDER BY due_at LIMIT $3) urgent
            UNION ALL
            SELECT * FROM (SELECT id, lane, due_at FROM event_batches
                WHERE lease IS NULL AND due_at IS NOT NULL AND webhook = $1 AND lane = 1
                    AND due_at <= $2 ORDER BY due_at LIMIT $3) direct
            UNION ALL
            SELECT * FROM (SELECT id, lane, due_at FROM event_batches
                WHERE lease IS NULL AND due_at IS NOT NULL AND webhook = $1 AND lane = 2
                    AND due_at <= $2 ORDER BY due_at LIMIT $3) campaigns) due
        ORDER BY lane, due_at LIMIT $3"
        )
    };
}

pub(super) const FIND_DUE_EVENTS: Sql = Sql {
    sqlite: find_due_events!("lower(hex(id))"),
    postgres: find_due_events!("encode(id, 'hex')"),
};

/// `$1`: `[[id, webhook, lane, count, body], ...]`, `$2`: a lease or `NULL`, `$3`: when they are due.
pub(super) const INSERT_EVENTS: Sql = Sql {
    sqlite: "
        INSERT INTO event_batches (id, webhook, lane, lease, due_at, tries, event_count, body)
        SELECT unhex(value->>0), value->>1, value->>2, $2, $3, $2 IS NOT NULL, value->>3, value->>4
        FROM jsonb_each($1)",
    postgres: "
        INSERT INTO event_batches (id, webhook, lane, lease, due_at, tries, event_count, body)
        SELECT decode(v->>0, 'hex'), v->>1, (v->>2)::smallint, $2::bigint, $3::bigint,
            ($2::bigint IS NOT NULL)::int, (v->>3)::int, v->>4
        FROM jsonb_array_elements($1::jsonb) t(v)",
};

/// `$1`: the lease of this node, `$2`: now, `$3`: `[id, ...]`. Those that another node took meanwhile
/// stay there. `due_at` becomes the time of the take, by which the node can give back exactly what it
/// took.
pub(super) const TAKE_EVENTS: Sql = Sql {
    sqlite: "
        UPDATE event_batches SET lease = $1, tries = tries + 1, due_at = $2
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($3)) AND lease IS NULL AND due_at <= $2
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0)
        RETURNING lower(hex(id)), lane, tries, event_count, body",
    postgres: "
        UPDATE event_batches SET lease = $1, tries = tries + 1, due_at = $2
        WHERE id = ANY(ARRAY(SELECT id FROM event_batches
            WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($3::jsonb) r(x)))
                AND lease IS NULL
            FOR UPDATE SKIP LOCKED)) AND due_at <= $2
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0 FOR KEY SHARE)
        RETURNING encode(id, 'hex'), lane, tries, event_count, body",
};

/// `$1`: `[id, ...]`, `$2`: the lease of this node, `$3`: the time of the take.
pub(super) const UNDO_TAKE: Sql = Sql {
    sqlite: "
        UPDATE event_batches SET lease = NULL, tries = tries - 1
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1)) AND lease = $2 AND due_at = $3",
    postgres: "
        UPDATE event_batches SET lease = NULL, tries = tries - 1
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND lease = $2 AND due_at = $3",
};

/// `$1`: `[id, ...]`. Whoever has the lease: the receiver has the events.
pub(super) const DELETE_EVENTS: Sql = Sql {
    sqlite: "DELETE FROM event_batches WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        DELETE FROM event_batches
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))",
};

/// `$1`: `[[id, due_at, error], ...]`, `$2`: the lease of this node. Without an error, the batch was not
/// sent, and only goes back.
pub(super) const PUT_EVENTS_BACK: Sql = Sql {
    sqlite: "
        UPDATE event_batches SET lease = NULL, last_error = coalesce(r.value->>2, last_error),
            due_at = CASE WHEN r.value->>2 IS NULL THEN due_at ELSE r.value->>1 END,
            tries = CASE WHEN r.value->>2 IS NULL THEN tries - 1 ELSE tries END
        FROM jsonb_each($1) r WHERE event_batches.id = unhex(r.value->>0) AND lease = $2",
    postgres: "
        UPDATE event_batches SET lease = NULL, last_error = coalesce(r.v->>2, last_error),
            due_at = CASE WHEN r.v->>2 IS NULL THEN due_at ELSE (r.v->>1)::bigint END,
            tries = CASE WHEN r.v->>2 IS NULL THEN tries - 1 ELSE tries END
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE event_batches.id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND lease = $2",
};

/// `$1`: `[webhook, ...]`, `$2`: the last ID of the page before, `$3`: 1 for those that failed, 0 for the
/// others or `NULL`, `$4`: the limit.
pub(super) const LIST_EVENTS: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), webhook, lane, lease, due_at, tries, event_count, last_error
        FROM event_batches
        WHERE id < $2 AND webhook IN (SELECT value FROM jsonb_each($1))
            AND (CAST($3 AS BIGINT) IS NULL
                OR CASE WHEN lease IS NOT NULL THEN 1 WHEN due_at IS NOT NULL THEN 0 ELSE 2 END = $3)
        ORDER BY id DESC LIMIT $4",
    postgres: "
        SELECT encode(id, 'hex'), webhook, lane, lease, due_at, tries, event_count, last_error
        FROM event_batches
        WHERE id < $2 AND webhook = ANY(ARRAY(SELECT jsonb_array_elements_text($1::jsonb)))
            AND (CAST($3 AS BIGINT) IS NULL
                OR CASE WHEN lease IS NOT NULL THEN 1 WHEN due_at IS NOT NULL THEN 0 ELSE 2 END = $3)
        ORDER BY id DESC LIMIT $4",
};

/// `$1`: `[webhook, ...]`, `$2`: the ID, `$3`: now. A batch that is being sent stays as it is.
pub(super) const REDELIVER: Sql = Sql {
    sqlite: "
        UPDATE event_batches SET due_at = CASE WHEN lease IS NULL THEN $3 ELSE due_at END,
            tries = CASE WHEN lease IS NULL THEN 0 ELSE tries END
        WHERE id = $2 AND webhook IN (SELECT value FROM jsonb_each($1))
        RETURNING lower(hex(id)), webhook, lane, lease, due_at, tries, event_count, last_error",
    postgres: "
        UPDATE event_batches SET due_at = CASE WHEN lease IS NULL THEN $3 ELSE due_at END,
            tries = CASE WHEN lease IS NULL THEN 0 ELSE tries END
        WHERE id = $2 AND webhook = ANY(ARRAY(SELECT jsonb_array_elements_text($1::jsonb)))
        RETURNING encode(id, 'hex'), webhook, lane, lease, due_at, tries, event_count, last_error",
};

/// Stores new batches in the transaction of what they tell. With a lease, this node sends them at
/// once, which is their first try. Without one, any node takes them.
pub(super) async fn insert_events(
    connection: &mut AnyConnection,
    engine: Engine,
    batches: &[EventBatch],
    lease: Option<NodeId>,
    due_at: Millis,
) -> sqlx::Result<()> {
    let rows = Rows::of(batches.iter().map(|batch| {
        let body = str::from_utf8(&batch.body).expect("JSON is UTF-8");
        let (id, lane) = (batch.id.hex(), batch.lane.number());
        (id, &batch.webhook, lane, batch.count, body)
    }));
    if rows.is_empty() {
        return Ok(());
    }
    let insert = sqlx::query(INSERT_EVENTS.text(engine))
        .bind(rows.text())
        .bind(lease)
        .bind(due_at);
    let inserted = insert.execute(connection).await?.rows_affected();
    row::expect(inserted, rows.count())
}

fn read_id(row: &AnyRow) -> sqlx::Result<EventBatchId> {
    Ok(EventBatchId(row::message_id(row, 0)?.0))
}

/// Reads a row of [`LIST_EVENTS`] or [`REDELIVER`].
fn read_record(row: &AnyRow) -> sqlx::Result<EventBatchRecord> {
    let lease: Option<NodeId> = row.try_get(3)?;
    let due_at: Option<Millis> = row.try_get(4)?;
    Ok(EventBatchRecord {
        id: read_id(row)?,
        webhook: row::text(row, 1)?,
        lane: row::number(row, 2)?,
        state: match (lease, due_at) {
            (Some(_), _) => EventBatchState::Sending,
            (None, Some(due_at)) => EventBatchState::Waiting(due_at),
            (None, None) => EventBatchState::Failed,
        },
        tries: row::number(row, 5)?,
        count: row::number(row, 6)?,
        last_error: row::optional_text(row, 7)?,
    })
}

/// Batches that this node wants to take, whose IDs it knows before it asks for them.
struct Take {
    engine: Engine,
    webhook: Arc<str>,
    node: NodeId,
    at: Millis,
    /// `[id, ...]`
    ids: String,
}

impl Take {
    async fn run(&self, connection: &mut AnyConnection) -> sqlx::Result<Vec<EventBatch>> {
        let rows = sqlx::query(TAKE_EVENTS.text(self.engine))
            .bind(self.node)
            .bind(self.at)
            .bind(&self.ids)
            .fetch_all(connection)
            .await?;
        let batches = rows.iter().map(|row| {
            let body: String = row.try_get(4)?;
            Ok(EventBatch {
                id: EventBatchId(row::message_id(row, 0)?.0),
                webhook: Arc::clone(&self.webhook),
                lane: row::number(row, 1)?,
                // Without them, the events can still be sent.
                tries: row::number(row, 2).unwrap_or(1),
                count: row::number(row, 3).unwrap_or(1),
                body: body.into(),
            })
        });
        let mut batches = batches.collect::<sqlx::Result<Vec<_>>>()?;
        batches.sort_unstable_by_key(|batch| (batch.lane, batch.id));
        Ok(batches)
    }

    async fn undo(&self, connection: &mut AnyConnection) -> sqlx::Result<()> {
        sqlx::query(UNDO_TAKE.text(self.engine))
            .bind(&self.ids)
            .bind(self.node)
            .bind(self.at)
            .execute(connection)
            .await?;
        Ok(())
    }
}

/// What became of batches, ready for their statements.
struct Ends {
    engine: Engine,
    node: NodeId,
    /// For [`DELETE_EVENTS`].
    delivered: Option<String>,
    /// For [`PUT_EVENTS_BACK`].
    others: Option<String>,
}

impl Ends {
    fn new(engine: Engine, node: NodeId, ended: &[EventsEnded]) -> Self {
        let mut delivered = Vec::new();
        let mut others = Vec::new();
        for ended in ended {
            let id = ended.id.hex();
            match &ended.end {
                EventsEnd::Delivered => delivered.push(id),
                EventsEnd::Later { due_at, error } => others.push((id, Some(due_at), Some(error))),
                EventsEnd::Failed { error } => others.push((id, None, Some(error))),
                EventsEnd::GivenBack => others.push((id, None, None)),
            }
        }
        Self {
            engine,
            node,
            delivered: (!delivered.is_empty()).then(|| to_json(&delivered)),
            others: (!others.is_empty()).then(|| to_json(&others)),
        }
    }

    async fn store(&self, connection: &mut AnyConnection) -> sqlx::Result<()> {
        if let Some(ids) = &self.delivered {
            let delete = sqlx::query(DELETE_EVENTS.text(self.engine)).bind(ids);
            delete.execute(&mut *connection).await?;
        }
        if let Some(rows) = &self.others {
            let put_back = sqlx::query(PUT_EVENTS_BACK.text(self.engine));
            let put_back = put_back.bind(rows).bind(self.node);
            put_back.execute(connection).await?;
        }
        Ok(())
    }
}

impl Store {
    /// The batches that were not delivered yet, newest first.
    pub async fn event_batches(
        &self,
        filter: &EventBatchFilter,
        page: Page<EventBatchId>,
    ) -> Result<EventBatchPage, StoreError> {
        let after = page.after.map_or([0xff; 16], |id| id.0);
        let query = sqlx::query(self.text(LIST_EVENTS))
            .bind(to_json(&filter.webhooks))
            .bind(after.to_vec())
            .bind(filter.status.map(EventBatchStatus::number))
            .bind(i64::from(page.limit) + 1);
        let batches = self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            let batches = rows.iter().map(|row| {
                let id = read_id(row)?;
                let skip = |error| {
                    error!(batch_id = %id, %error, "cannot read a batch of events, so it is not listed");
                };
                Ok((id, read_record(row).map_err(skip).ok()))
            });
            batches.collect::<sqlx::Result<Vec<_>>>()
        });
        let mut batches = batches.await?;
        let has_more = batches.len() > page.limit as usize;
        batches.truncate(page.limit as usize);
        let next = batches.last().filter(|_| has_more).map(|(id, _)| *id);
        let batches = batches.into_iter().filter_map(|(_, batch)| batch);
        let batches = batches.collect();
        Ok(EventBatchPage { batches, next })
    }

    /// Makes a batch of one of these webhooks due at once, with all its tries again. `None` when there
    /// is none, such as after it was delivered.
    pub async fn redeliver(
        &self,
        webhooks: &BTreeSet<Arc<str>>,
        id: EventBatchId,
    ) -> Result<Option<EventBatchRecord>, StoreError> {
        let redeliver = self.text(REDELIVER);
        let input = (to_json(webhooks), id.0.to_vec(), now());
        let update = self.writer.run(
            Queue::Other,
            input,
            move |(webhooks, id, now), connection| {
                Box::pin(async move {
                    let query = sqlx::query(redeliver).bind(webhooks).bind(id).bind(*now);
                    let row = query.fetch_optional(connection).await?;
                    row.as_ref().map(read_record).transpose()
                })
            },
        );
        update.await
    }

    async fn take(&self, webhook: &str, limit: u32) -> Result<Vec<EventBatch>, StoreError> {
        let at = now();
        let query = sqlx::query(self.text(FIND_DUE_EVENTS))
            .bind(webhook)
            .bind(at)
            .bind(i64::from(limit));
        // Reads first, so that looking for work does not keep others from writing.
        let ids = self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            let ids = rows.iter().map(|row| row::text(row, 0));
            ids.collect::<sqlx::Result<Vec<_>>>()
        });
        let ids = ids.await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let take = Arc::new(Take {
            engine: self.engine,
            webhook: webhook.into(),
            node: self.lease.node(),
            at,
            ids: to_json(&ids),
        });
        let input = Arc::clone(&take);
        let run = self.writer.run(Queue::Other, input, |take, connection| {
            Box::pin(take.run(connection))
        });
        let taken = run.await;
        if let Err(StoreError::Unconfirmed(_)) = &taken {
            tokio::spawn(self.clone().undo_take(take));
        }
        taken
    }

    /// Gives batches back that may have the lease of this node, although nobody has them in memory. They
    /// would wait until the node stops. An outage can be longer than the lease, which then goes on with
    /// the same number.
    async fn undo_take(self, take: Arc<Take>) {
        let undo = |_| {
            let input = Arc::clone(&take);
            self.writer.run(Queue::Other, input, |take, connection| {
                Box::pin(take.undo(connection))
            })
        };
        if let Err(error) = self.insist(take.node, undo).await
            && !error.is_closed()
        {
            error!(%error, "events wait until this node stops, because it cannot give them back");
        }
    }
}

impl EventQueue for Store {
    fn take_events<'a>(
        &'a self,
        webhook: &'a str,
        limit: u32,
    ) -> BoxFuture<'a, Result<Vec<EventBatch>, StoreError>> {
        Box::pin(self.take(webhook, limit))
    }

    fn end_events(&self, ended: Vec<EventsEnded>) -> BoxFuture<'_, Result<(), StoreError>> {
        let ends = Ends::new(self.engine, self.lease.node(), &ended);
        let run = self.writer.run(Queue::Other, ends, |ends, connection| {
            Box::pin(ends.store(connection))
        });
        Box::pin(run)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::{lease::Moment, testing::TestDatabase};

    /// After a commit without an answer, nobody knows whether the node has the batches.
    #[tokio::test]
    async fn gives_back_what_a_failed_take_may_have_taken() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let batch = EventBatch {
            id: EventBatchId::new(),
            webhook: "main".into(),
            lane: Lane::Direct,
            tries: 0,
            count: 1,
            body: "{}".into(),
        };
        let ids = to_json(&[batch.id.hex()]);
        let engine = store.engine;
        let insert = store
            .writer
            .run(Queue::Other, batch, move |batch, connection| {
                let batches = std::slice::from_ref(batch);
                Box::pin(insert_events(connection, engine, batches, None, 0))
            });
        insert.await.unwrap();

        let take = |at| {
            Arc::new(Take {
                engine: store.engine,
                webhook: "main".into(),
                node: store.lease.node(),
                at,
                ids: ids.clone(),
            })
        };
        let taken = store.take("main", 1).await.unwrap();
        assert_eq!(taken[0].tries, 1);
        let at = store.read(async |connection| {
            let query = sqlx::query("SELECT due_at FROM event_batches");
            query.fetch_one(connection).await?.try_get(0)
        });
        let at: Millis = at.await.unwrap();
        // Another take of the same node keeps what it has.
        store.clone().undo_take(take(at - 1)).await;
        assert!(store.take("main", 1).await.unwrap().is_empty());
        // The database was away for longer than the lease.
        store.lease.renewed(Moment::long_ago(), 1);
        assert!(!store.lease.is_held());
        store.clone().undo_take(take(at)).await;
        let taken = store.take("main", 1).await.unwrap();
        assert_eq!(taken[0].tries, 1);
    }

    #[tokio::test]
    async fn gives_nothing_back_after_the_store_is_closed() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let take = Arc::new(Take {
            engine: store.engine,
            webhook: "main".into(),
            node: store.lease.node(),
            at: 1,
            ids: "[]".into(),
        });
        store.close().await;
        tokio::time::pause();
        let undo = store.clone().undo_take(take);
        let undo = tokio::time::timeout(Duration::from_hours(1), undo).await;
        undo.expect("it does not repeat what cannot work");
    }
}
