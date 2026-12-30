//! Background work that one node does at a time, and the deletion of old records.

use std::time::Duration;

use sqlx::{Any, AnyConnection, Encode, Row, Type};

use super::{Queue, Store, StoreError, engine::Engine, nodes::GRACE, row, rows::to_json, sql::Sql};
use crate::model::{EventBatchId, MessageId, Millis, millis, now};

/// How many rows of messages or event batches a step reads. The rows that it deletes are neighbours.
const ROWS_PER_STEP: i64 = 500;

/// Of all messages in a step. One with more ends in several steps.
const DELIVERIES_PER_STEP: i64 = 1_000;

/// For devices and keys, whose rows are all over the file.
const SCATTERED_ROWS_PER_STEP: i64 = 200;

/// How long a request can be repeated with the same `Idempotency-Key`.
const KEY_LIFETIME: Duration = Duration::from_hours(24);

/// After this time, no webhook tries a batch any more. One that still waits belongs to a webhook that
/// is no longer in the configuration.
const MAX_EVENT_AGE: Duration = Duration::from_hours(24 * 4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chore {
    Prune,
    Erase,
}

impl Chore {
    pub const ALL: &[Self] = &[Self::Prune, Self::Erase];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Prune => "prune",
            Self::Erase => "erase",
        }
    }
}

/// The right to do a chore. Another node gets it when the lease of this one ends.
#[derive(Debug)]
pub struct ChoreGuard {
    pub chore: Chore,
    /// Where the last node stopped.
    pub cursor: Option<Box<str>>,
}

/// Where a pass over old records is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrunePlace {
    /// The next page begins at this message.
    Messages(MessageId),
    /// The next page begins after this batch.
    EventBatches(EventBatchId),
    Devices,
    IdempotencyKeys,
}

impl Default for PrunePlace {
    fn default() -> Self {
        Self::Messages(MessageId([0; 16]))
    }
}

/// What a step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneStep {
    /// The rows that it deleted.
    pub rows: u64,
    /// `None` after the last step.
    pub next: Option<PrunePlace>,
}

/// `$1`: this node, `$2`: the chore, `$3`: now, `$4`: when the lease of a node that works must end at the
/// earliest. This node can have the chore already, after a step that failed.
pub(super) const TAKE_CHORE: Sql = Sql::same(
    "
        UPDATE chores SET lease = $1 WHERE name = $2 AND due_at <= $3
            AND (lease IS NULL OR lease = $1 OR NOT EXISTS (SELECT 1 FROM nodes
                WHERE nodes.id = chores.lease AND nodes.lease_until >= $4))
        RETURNING cursor",
);

/// `$1` and `$2`: the first message, and the end, `$3`: the limit.
pub(super) const OLD_MESSAGES: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), finished_at FROM messages WHERE id >= $1 AND id < $2
        ORDER BY id LIMIT $3",
    postgres: "
        SELECT encode(id, 'hex'), finished_at FROM messages WHERE id >= $1 AND id < $2
        ORDER BY id LIMIT $3",
};

/// `$1`: `[message, ...]`, `$2`: how many rows go. When there are not more, none does.
pub(super) const DELETE_SOME_DELIVERIES: Sql = Sql {
    sqlite: "
        DELETE FROM deliveries WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1))
            AND (message_id, user_id, device_id) < (SELECT message_id, user_id, device_id
                FROM deliveries WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1))
                ORDER BY message_id, user_id, device_id LIMIT 1 OFFSET $2)",
    postgres: "
        DELETE FROM deliveries
        WHERE message_id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND (message_id, user_id, device_id) < (SELECT message_id, user_id, device_id
                FROM deliveries WHERE message_id = ANY(ARRAY(
                    SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
                ORDER BY message_id, user_id, device_id LIMIT 1 OFFSET $2)",
};

/// `$1`: `[message, ...]`
pub(super) const DELETE_DELIVERIES: Sql = Sql {
    sqlite: "DELETE FROM deliveries WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        DELETE FROM deliveries
        WHERE message_id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))",
};

/// `$1`: `[message, ...]`
pub(super) const DELETE_MESSAGES: Sql = Sql {
    sqlite: "DELETE FROM messages WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        DELETE FROM messages
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))",
};

/// `$1`: the last batch of the page before, `$2`: the end, `$3`: the limit.
pub(super) const OLD_EVENT_BATCHES: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), due_at FROM event_batches WHERE id > $1 AND id < $2
        ORDER BY id LIMIT $3",
    postgres: "
        SELECT encode(id, 'hex'), due_at FROM event_batches WHERE id > $1 AND id < $2
        ORDER BY id LIMIT $3",
};

/// `$1`: `[id, ...]`, `$2`: the end of those that go although they still wait. Somebody may have asked
/// for one of the others again meanwhile.
pub(super) const DELETE_EVENT_BATCHES: Sql = Sql {
    sqlite: "
        DELETE FROM event_batches WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))
            AND lease IS NULL AND (due_at IS NULL OR id < $2)",
    postgres: "
        DELETE FROM event_batches
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND lease IS NULL AND (due_at IS NULL OR id < $2)",
};

/// `$1`: the last time, `$2`: the limit. More rows go when they have the same time.
macro_rules! delete_devices {
    ($least:literal) => {
        concat!(
            "
        DELETE FROM devices WHERE removed_at IS NOT NULL AND removed_at <= ",
            $least,
            "($1, coalesce((SELECT removed_at FROM devices WHERE removed_at IS NOT NULL
                ORDER BY removed_at LIMIT 1 OFFSET $2 - 1), $1))"
        )
    };
}

pub(super) const DELETE_DEVICES: Sql = Sql {
    sqlite: delete_devices!("min"),
    postgres: delete_devices!("least"),
};

/// `$1`: the end of the messages whose keys go, `$2`: the limit.
macro_rules! delete_keys {
    ($least:literal) => {
        concat!(
            "
        DELETE FROM idempotency_keys WHERE first_id <= ",
            $least,
            "($1, coalesce((SELECT first_id FROM idempotency_keys
                ORDER BY first_id LIMIT 1 OFFSET $2 - 1), $1))"
        )
    };
}

pub(super) const DELETE_KEYS: Sql = Sql {
    sqlite: delete_keys!("min"),
    postgres: delete_keys!("least"),
};

/// Deletes messages with their deliveries. Returns the number of rows, and whether the messages are
/// gone. When they have too many deliveries for one step, only some of those go.
async fn delete_messages(
    connection: &mut AnyConnection,
    engine: Engine,
    ids: &str,
) -> sqlx::Result<(u64, bool)> {
    let some = sqlx::query(DELETE_SOME_DELIVERIES.text(engine))
        .bind(ids)
        .bind(DELIVERIES_PER_STEP)
        .execute(&mut *connection)
        .await?;
    if some.rows_affected() > 0 {
        return Ok((some.rows_affected(), false));
    }
    let mut rows = 0;
    for delete in [DELETE_DELIVERIES, DELETE_MESSAGES] {
        let delete = sqlx::query(delete.text(engine)).bind(ids);
        rows += delete.execute(&mut *connection).await?.rows_affected();
    }
    Ok((rows, true))
}

impl Store {
    /// Takes a chore that is due and that no other node does.
    pub async fn take_chore(&self, chore: Chore) -> Result<Option<ChoreGuard>, StoreError> {
        let take = self.text(TAKE_CHORE);
        let input = (chore, self.lease.node(), now());
        let taken = self
            .writer
            .run(Queue::Other, input, move |(chore, node, now), connection| {
                Box::pin(async move {
                    // There is always something to prune. An erasure adds its chore itself.
                    if *chore == Chore::Prune {
                        sqlx::query(
                            "INSERT INTO chores (name, due_at) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                        )
                        .bind(chore.name())
                        .bind(*now)
                        .execute(&mut *connection)
                        .await?;
                    }
                    let row = sqlx::query(take)
                        .bind(*node)
                        .bind(chore.name())
                        .bind(*now)
                        .bind(*now - millis(GRACE))
                        .fetch_optional(connection)
                        .await?;
                    row.map(|row| {
                        Ok(ChoreGuard {
                            chore: *chore,
                            cursor: row::optional_text(&row, 0)?,
                        })
                    })
                    .transpose()
                })
            });
        taken.await
    }

    /// Stores how far it is, so that another node can go on there. `false` when another node has the
    /// chore now.
    pub async fn save_chore(&self, guard: &ChoreGuard) -> Result<bool, StoreError> {
        let input = (guard.chore, guard.cursor.clone(), self.lease.node());
        let save = self
            .writer
            .run(Queue::Other, input, |(chore, cursor, node), connection| {
                Box::pin(async move {
                    let save =
                        sqlx::query("UPDATE chores SET cursor = $1 WHERE name = $2 AND lease = $3")
                            .bind(cursor.as_deref())
                            .bind(chore.name())
                            .bind(*node);
                    Ok(save.execute(connection).await?.rows_affected() == 1)
                })
            });
        save.await
    }

    /// Gives the chore back until this time. The next node goes on at its cursor.
    pub async fn end_chore(&self, guard: ChoreGuard, next_at: Millis) -> Result<(), StoreError> {
        let input = (guard, next_at, self.lease.node());
        let end = self
            .writer
            .run(Queue::Other, input, |(guard, next_at, node), connection| {
                Box::pin(async move {
                    sqlx::query(
                        "UPDATE chores SET lease = NULL, due_at = $1, cursor = $2 \
                         WHERE name = $3 AND lease = $4",
                    )
                    .bind(*next_at)
                    .bind(guard.cursor.as_deref())
                    .bind(guard.chore.name())
                    .bind(*node)
                    .execute(connection)
                    .await?;
                    Ok(())
                })
            });
        end.await
    }

    /// Deletes a page of the records of work that finished before this time, and of idempotency keys
    /// after 24 hours.
    pub async fn prune(&self, before: Millis, place: PrunePlace) -> Result<PruneStep, StoreError> {
        let (rows, next) = match place {
            PrunePlace::Messages(first) => {
                let (rows, next) = self.prune_messages(before, first).await?;
                let batches = PrunePlace::EventBatches(EventBatchId([0; 16]));
                (rows, Some(next.map_or(batches, PrunePlace::Messages)))
            }
            PrunePlace::EventBatches(after) => {
                let (rows, next) = self.prune_event_batches(before, after).await?;
                let next = next.map_or(PrunePlace::Devices, PrunePlace::EventBatches);
                (rows, Some(next))
            }
            PrunePlace::Devices => {
                let (rows, is_done) = self.delete_first(DELETE_DEVICES, before - 1).await?;
                let next = if is_done {
                    PrunePlace::IdempotencyKeys
                } else {
                    place
                };
                (rows, Some(next))
            }
            PrunePlace::IdempotencyKeys => {
                let end = MessageId::first_at(now() - millis(KEY_LIFETIME));
                let (rows, is_done) = self.delete_first(DELETE_KEYS, end.0.to_vec()).await?;
                (rows, (!is_done).then_some(place))
            }
        };
        Ok(PruneStep { rows, next })
    }

    /// Returns the rows that are gone, and where the next page begins.
    async fn prune_messages(
        &self,
        before: Millis,
        first: MessageId,
    ) -> Result<(u64, Option<MessageId>), StoreError> {
        let find = sqlx::query(self.text(OLD_MESSAGES))
            .bind(first.0.to_vec())
            .bind(MessageId::first_at(before).0.to_vec())
            .bind(ROWS_PER_STEP);
        let page = self.read(async |connection| {
            let rows = find.fetch_all(connection).await?;
            let rows = rows.iter();
            rows.map(|row| Ok((row::message_id(row, 0)?, row.try_get(1)?)))
                .collect::<sqlx::Result<Vec<(MessageId, Millis)>>>()
        });
        let page = page.await?;
        let next = page.last().map(|(last, _)| last.nth(1));
        let next = next.filter(|_| page.len() == ROWS_PER_STEP as usize);
        // One that waited for long is older than its end.
        let old = page.iter().filter(|(_, finished_at)| *finished_at < before);
        let old: Vec<_> = old.map(|(id, _)| id.hex()).collect();
        if old.is_empty() {
            return Ok((0, next));
        }
        let engine = self.engine;
        let delete = self
            .writer
            .run(Queue::Other, to_json(&old), move |ids, connection| {
                Box::pin(delete_messages(connection, engine, ids))
            });
        let (rows, are_gone) = delete.await?;
        Ok((rows, if are_gone { next } else { Some(first) }))
    }

    /// Returns the rows that are gone, and the last batch of the page when there can be more.
    async fn prune_event_batches(
        &self,
        before: Millis,
        after: EventBatchId,
    ) -> Result<(u64, Option<EventBatchId>), StoreError> {
        let find = sqlx::query(self.text(OLD_EVENT_BATCHES))
            .bind(after.0.to_vec())
            .bind(EventBatchId::first_at(before).0.to_vec())
            .bind(ROWS_PER_STEP);
        let page = self.read(async |connection| {
            let rows = find.fetch_all(connection).await?;
            let rows = rows.iter();
            rows.map(|row| Ok((EventBatchId(row::message_id(row, 0)?.0), row.try_get(1)?)))
                .collect::<sqlx::Result<Vec<(EventBatchId, Option<Millis>)>>>()
        });
        let page = page.await?;
        let last = page.last().map(|(last, _)| *last);
        let last = last.filter(|_| page.len() == ROWS_PER_STEP as usize);
        let forgotten = EventBatchId::first_at(before.min(now() - millis(MAX_EVENT_AGE)));
        let old = page.iter();
        let old = old.filter(|(id, due_at)| due_at.is_none() || *id < forgotten);
        let old: Vec<_> = old.map(|(id, _)| id.hex()).collect();
        if old.is_empty() {
            return Ok((0, last));
        }
        let text = self.text(DELETE_EVENT_BATCHES);
        let input = (to_json(&old), forgotten.0.to_vec());
        let delete = self
            .writer
            .run(Queue::Other, input, move |(ids, forgotten), connection| {
                Box::pin(async move {
                    let delete = sqlx::query(text).bind(ids).bind(forgotten);
                    Ok(delete.execute(connection).await?.rows_affected())
                })
            });
        Ok((delete.await?, last))
    }

    /// Deletes the first rows of an index, up to this value. Returns their number, and whether there are
    /// no more.
    async fn delete_first<T>(&self, statement: Sql, last: T) -> Result<(u64, bool), StoreError>
    where
        T: Clone + Send + Sync + Type<Any> + for<'q> Encode<'q, Any> + 'static,
    {
        let text = self.text(statement);
        let delete = self
            .writer
            .run(Queue::Other, last, move |last, connection| {
                Box::pin(async move {
                    let delete = sqlx::query(text)
                        .bind(last.clone())
                        .bind(SCATTERED_ROWS_PER_STEP);
                    Ok(delete.execute(connection).await?.rows_affected())
                })
            });
        let rows = delete.await?;
        Ok((rows, rows < SCATTERED_ROWS_PER_STEP as u64))
    }
}
