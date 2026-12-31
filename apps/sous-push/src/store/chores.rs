//! Background work that one node does at a time, and the deletion of old records.

use std::time::Duration;

use sqlx::{Any, AnyConnection, Encode, Row, Type};

use super::{Queue, Store, StoreError, engine::Engine, nodes::GRACE, row, rows::to_json, sql::Sql};
use crate::model::{CampaignId, EventBatchId, MessageId, Millis, NodeId, millis, now};

/// How many rows of messages or event batches a step reads. The rows that it deletes are neighbours.
const ROWS_PER_STEP: i64 = 500;

/// Of all messages in a step. One with more ends in several steps.
const DELIVERIES_PER_STEP: i64 = 1_000;

/// For devices and keys, whose rows are all over the file.
const SCATTERED_ROWS_PER_STEP: i64 = 200;

/// How long a request can be repeated with the same `Idempotency-Key`.
const KEY_LIFETIME: Duration = Duration::from_hours(24);

/// After this time past `due_at`, no webhook tries a batch any more. One that still waits belongs
/// to a webhook that is no longer in the configuration.
const MAX_EVENT_AGE: Duration = Duration::from_hours(24 * 4);

/// Frequency limit windows are at most a week, so older counters are never read again.
const MAX_COUNTER_AGE: Duration = Duration::from_hours(24 * 8);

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

/// Cursor for paging through `user_counters` during pruning.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CounterCursor {
    pub app: Box<str>,
    pub user: Box<str>,
    pub name: Box<str>,
}

/// Cursor for paging through `activities` during pruning.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityCursor {
    pub app: Box<str>,
    pub user: Box<str>,
    pub device: Box<str>,
    pub kind: Box<str>,
    pub name: Box<str>,
}

/// Where a pass over old records is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrunePlace {
    /// The next page begins at this message.
    Messages(MessageId),
    /// The next page begins at this campaign.
    Campaigns(CampaignId),
    /// The next page begins after this batch.
    EventBatches(EventBatchId),
    Devices,
    IdempotencyKeys,
    /// What is only stored for a time about users.
    Users,
    /// The next page begins after `(app, user_id, name)`.
    UserCounters(Box<CounterCursor>),
    /// The next page begins after `(app, user_id, device_id, kind, name)`.
    Activities(Box<ActivityCursor>),
    /// The next page begins after this dead node ID.
    SocketConnections(NodeId),
}

impl Default for PrunePlace {
    fn default() -> Self {
        Self::Messages(MessageId([0; 16]))
    }
}

/// What a step did.
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// `$1`: `[id, ...]`, `$2`: cutoff `due_at` for stale waiting batches (more than 4 days ago).
/// Somebody may have asked for one of the others again meanwhile.
pub(super) const DELETE_EVENT_BATCHES: Sql = Sql {
    sqlite: "
        DELETE FROM event_batches WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))
            AND lease IS NULL AND (due_at IS NULL OR due_at < $2)",
    postgres: "
        DELETE FROM event_batches
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND lease IS NULL AND (due_at IS NULL OR due_at < $2)",
};

/// `$1` and `$2`: the first campaign, and the end, `$3`: the limit.
pub(super) const OLD_CAMPAIGNS: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), finished_at FROM campaigns WHERE id >= $1 AND id < $2
        ORDER BY id LIMIT $3",
    postgres: "
        SELECT encode(id, 'hex'), finished_at FROM campaigns WHERE id >= $1 AND id < $2
        ORDER BY id LIMIT $3",
};

macro_rules! delete_by_campaign_id {
    ($table:literal, $column:literal) => {
        Sql {
            sqlite: concat!(
                "DELETE FROM ",
                $table,
                " WHERE ",
                $column,
                " IN (SELECT unhex(value) FROM jsonb_each($1))"
            ),
            postgres: concat!(
                "
        DELETE FROM ",
                $table,
                " WHERE ",
                $column,
                " = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))"
            ),
        }
    };
}

pub(super) const DELETE_CAMPAIGN_TRACKING: Sql =
    delete_by_campaign_id!("campaign_tracking", "campaign_id");
pub(super) const DELETE_CAMPAIGN_COUNTS: Sql =
    delete_by_campaign_id!("campaign_counts", "campaign_id");
pub(super) const DELETE_CAMPAIGN_PARTS: Sql =
    delete_by_campaign_id!("campaign_parts", "campaign_id");
pub(super) const DELETE_CAMPAIGNS: Sql = delete_by_campaign_id!("campaigns", "id");

/// `$1..=$3`: last `(app, user_id, name)`, `$4`: limit.
pub(super) const OLD_COUNTERS: Sql = Sql::same(
    "
        SELECT app, user_id, name, window_start FROM user_counters
        WHERE (app, user_id, name) > ($1, $2, $3)
        ORDER BY app, user_id, name LIMIT $4",
);

/// `$1`: `[[app, user_id, name], ...]`, `$2`: cutoff `window_start`.
pub(super) const DELETE_COUNTERS: Sql = Sql {
    sqlite: "
        DELETE FROM user_counters WHERE (app, user_id, name) IN (
            SELECT value->>0, value->>1, value->>2 FROM jsonb_each($1)) AND window_start < $2",
    postgres: "
        DELETE FROM user_counters USING jsonb_array_elements($1::jsonb) r(v)
        WHERE app = ANY(ARRAY[r.v->>0]) AND user_id = r.v->>1 AND name = r.v->>2
            AND window_start < $2",
};

/// `$1..=$5`: last `(app, user_id, device_id, kind, name)`, `$6`: limit.
pub(super) const OLD_ACTIVITIES: Sql = Sql::same(
    "
        SELECT app, user_id, device_id, kind, name, expires_at FROM activities
        WHERE (app, user_id, device_id, kind, name) > ($1, $2, $3, $4, $5)
        ORDER BY app, user_id, device_id, kind, name LIMIT $6",
);

/// `$1`: `[[app, user_id, device_id, kind, name], ...]`, `$2`: now.
pub(super) const DELETE_ACTIVITIES: Sql = Sql {
    sqlite: "
        DELETE FROM activities WHERE (app, user_id, device_id, kind, name) IN (
            SELECT value->>0, value->>1, value->>2, value->>3, value->>4 FROM jsonb_each($1))
            AND expires_at <= $2",
    postgres: "
        DELETE FROM activities USING jsonb_array_elements($1::jsonb) r(v)
        WHERE app = ANY(ARRAY[r.v->>0]) AND user_id = r.v->>1 AND device_id = r.v->>2
            AND kind = r.v->>3 AND name = r.v->>4 AND expires_at <= $2",
};

/// `$1`: last node ID, `$2`: limit.
pub(super) const OLD_SOCKET_CONNECTIONS: Sql = Sql::same(
    "
        SELECT node FROM socket_connections
        WHERE node > $1 AND NOT EXISTS (SELECT 1 FROM nodes WHERE nodes.id = socket_connections.node)
        ORDER BY node LIMIT $2",
);

/// `$1`: `[node, ...]`.
pub(super) const DELETE_SOCKET_CONNECTIONS: Sql = Sql {
    sqlite: "
        DELETE FROM socket_connections WHERE node IN (SELECT value FROM jsonb_each($1))
            AND NOT EXISTS (SELECT 1 FROM nodes WHERE nodes.id = socket_connections.node)",
    postgres: "
        DELETE FROM socket_connections
        WHERE node = ANY(ARRAY(SELECT (x)::bigint FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND NOT EXISTS (SELECT 1 FROM nodes WHERE nodes.id = socket_connections.node)",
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

/// `$1`: now, `$2`: the limit. The order of the two statements does not matter.
macro_rules! first_old_users {
    ($change:literal, $least:literal, $filter:literal) => {
        concat!(
            "
        ",
            $change,
            " WHERE old_at IS NOT NULL AND old_at <= ",
            $least,
            "($1, coalesce((SELECT old_at FROM users WHERE old_at IS NOT NULL",
            $filter,
            "
                ORDER BY old_at LIMIT 1 OFFSET $2 - 1), $1))",
            $filter
        )
    };
}

/// Users without preferences.
pub(super) const DELETE_OLD_USERS: Sql = Sql {
    sqlite: first_old_users!("DELETE FROM users", "min", " AND preferences IS NULL"),
    postgres: first_old_users!("DELETE FROM users", "least", " AND preferences IS NULL"),
};

/// Users who keep their preferences.
pub(super) const FORGET_OLD_FACTS: Sql = Sql {
    sqlite: first_old_users!(
        "UPDATE users SET online = NULL, status_at = NULL, online_until = NULL, clears = NULL,
            old_at = NULL",
        "min",
        " AND preferences IS NOT NULL"
    ),
    postgres: first_old_users!(
        "UPDATE users SET online = NULL, status_at = NULL, online_until = NULL, clears = NULL,
            old_at = NULL",
        "least",
        " AND preferences IS NOT NULL"
    ),
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, TAKE_CHORE),
    (super::sql::PlanKind::Batch, DELETE_SOME_DELIVERIES),
    (super::sql::PlanKind::Batch, DELETE_DELIVERIES),
    (super::sql::PlanKind::Batch, DELETE_MESSAGES),
    (super::sql::PlanKind::Batch, DELETE_CAMPAIGN_TRACKING),
    (super::sql::PlanKind::Batch, DELETE_CAMPAIGN_COUNTS),
    (super::sql::PlanKind::Batch, DELETE_CAMPAIGN_PARTS),
    (super::sql::PlanKind::Batch, DELETE_CAMPAIGNS),
    (super::sql::PlanKind::Batch, DELETE_EVENT_BATCHES),
    (super::sql::PlanKind::Batch, DELETE_DEVICES),
    (super::sql::PlanKind::Batch, DELETE_KEYS),
    (super::sql::PlanKind::Batch, DELETE_OLD_USERS),
    (super::sql::PlanKind::Batch, FORGET_OLD_FACTS),
    (super::sql::PlanKind::Batch, DELETE_COUNTERS),
    (super::sql::PlanKind::Batch, DELETE_ACTIVITIES),
    (super::sql::PlanKind::Batch, DELETE_SOCKET_CONNECTIONS),
    (super::sql::PlanKind::Reader, OLD_MESSAGES),
    (super::sql::PlanKind::Reader, OLD_CAMPAIGNS),
    (super::sql::PlanKind::Reader, OLD_EVENT_BATCHES),
    (super::sql::PlanKind::Reader, OLD_COUNTERS),
    (super::sql::PlanKind::Reader, OLD_ACTIVITIES),
    (super::sql::PlanKind::Reader, OLD_SOCKET_CONNECTIONS),
];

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
                let campaigns = PrunePlace::Campaigns(CampaignId([0; 16]));
                (rows, Some(next.map_or(campaigns, PrunePlace::Messages)))
            }
            PrunePlace::Campaigns(first) => {
                let (rows, next) = self.prune_campaigns(before, first).await?;
                let batches = PrunePlace::EventBatches(EventBatchId([0; 16]));
                (rows, Some(next.map_or(batches, PrunePlace::Campaigns)))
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
                    PrunePlace::Devices
                };
                (rows, Some(next))
            }
            PrunePlace::IdempotencyKeys => {
                let end = MessageId::first_at(now() - millis(KEY_LIFETIME));
                let (rows, is_done) = self.delete_first(DELETE_KEYS, end.0.to_vec()).await?;
                let next = if is_done {
                    PrunePlace::Users
                } else {
                    PrunePlace::IdempotencyKeys
                };
                (rows, Some(next))
            }
            PrunePlace::Users => {
                let at = now();
                let (deleted, all_deleted) = self.delete_first(DELETE_OLD_USERS, at).await?;
                let (changed, all_changed) = self.delete_first(FORGET_OLD_FACTS, at).await?;
                let next = if all_deleted && all_changed {
                    PrunePlace::UserCounters(Box::default())
                } else {
                    PrunePlace::Users
                };
                (deleted + changed, Some(next))
            }
            PrunePlace::UserCounters(after) => {
                let (rows, next) = self.prune_counters(&after).await?;
                let next = next.map_or_else(
                    || PrunePlace::Activities(Box::default()),
                    PrunePlace::UserCounters,
                );
                (rows, Some(next))
            }
            PrunePlace::Activities(after) => {
                let (rows, next) = self.prune_activities(&after).await?;
                let next = next.map_or(
                    PrunePlace::SocketConnections(NodeId::MIN),
                    PrunePlace::Activities,
                );
                (rows, Some(next))
            }
            PrunePlace::SocketConnections(after) => {
                let (rows, next) = self.prune_socket_connections(after).await?;
                (rows, next.map(PrunePlace::SocketConnections))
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
        let stale_due = now() - millis(MAX_EVENT_AGE);
        let old = page.iter();
        let old = old.filter(|(_, due_at)| due_at.is_none_or(|at| at < stale_due));
        let old: Vec<_> = old.map(|(id, _)| id.hex()).collect();
        if old.is_empty() {
            return Ok((0, last));
        }
        let text = self.text(DELETE_EVENT_BATCHES);
        let input = (to_json(&old), stale_due);
        let delete = self
            .writer
            .run(Queue::Other, input, move |(ids, stale_due), connection| {
                Box::pin(async move {
                    let delete = sqlx::query(text).bind(ids).bind(*stale_due);
                    Ok(delete.execute(connection).await?.rows_affected())
                })
            });
        Ok((delete.await?, last))
    }

    async fn prune_campaigns(
        &self,
        before: Millis,
        first: CampaignId,
    ) -> Result<(u64, Option<CampaignId>), StoreError> {
        let find = sqlx::query(self.text(OLD_CAMPAIGNS))
            .bind(first.0.to_vec())
            .bind(CampaignId::first_at(before).0.to_vec())
            .bind(ROWS_PER_STEP);
        let page = self.read(async |connection| {
            let rows = find.fetch_all(connection).await?;
            rows.iter()
                .map(|row| Ok((CampaignId(row::message_id(row, 0)?.0), row.try_get(1)?)))
                .collect::<sqlx::Result<Vec<(CampaignId, Option<Millis>)>>>()
        });
        let page = page.await?;
        let next = page.last().map(|(last, _)| last.nth(1));
        let next = next.filter(|_| page.len() == ROWS_PER_STEP as usize);
        let old: Vec<_> = page
            .iter()
            .filter(|(_, finished_at)| finished_at.is_some_and(|at| at < before))
            .map(|(id, _)| id.hex())
            .collect();
        if old.is_empty() {
            return Ok((0, next));
        }
        let engine = self.engine;
        let delete = self
            .writer
            .run(Queue::Other, to_json(&old), move |ids, connection| {
                Box::pin(async move {
                    let mut rows = 0;
                    for statement in [
                        DELETE_CAMPAIGN_TRACKING,
                        DELETE_CAMPAIGN_COUNTS,
                        DELETE_CAMPAIGN_PARTS,
                        DELETE_CAMPAIGNS,
                    ] {
                        let query = sqlx::query(statement.text(engine)).bind(ids);
                        rows += query.execute(&mut *connection).await?.rows_affected();
                    }
                    Ok(rows)
                })
            });
        Ok((delete.await?, next))
    }

    async fn prune_counters(
        &self,
        after: &CounterCursor,
    ) -> Result<(u64, Option<Box<CounterCursor>>), StoreError> {
        let find = sqlx::query(self.text(OLD_COUNTERS))
            .bind(&*after.app)
            .bind(&*after.user)
            .bind(&*after.name)
            .bind(ROWS_PER_STEP);
        let page = self.read(async |connection| {
            let rows = find.fetch_all(connection).await?;
            rows.iter()
                .map(|row| {
                    Ok((
                        row::text(row, 0)?,
                        row::text(row, 1)?,
                        row::text(row, 2)?,
                        row.try_get::<Millis, _>(3)?,
                    ))
                })
                .collect::<sqlx::Result<Vec<_>>>()
        });
        let page = page.await?;
        let next = page
            .last()
            .filter(|_| page.len() == ROWS_PER_STEP as usize)
            .map(|(app, user, name, _)| {
                Box::new(CounterCursor {
                    app: app.clone(),
                    user: user.clone(),
                    name: name.clone(),
                })
            });
        let cutoff = now() - millis(MAX_COUNTER_AGE);
        let old: Vec<_> = page
            .iter()
            .filter(|(_, _, _, start)| *start < cutoff)
            .map(|(app, user, name, _)| (&**app, &**user, &**name))
            .collect();
        if old.is_empty() {
            return Ok((0, next));
        }
        let text = self.text(DELETE_COUNTERS);
        let input = (to_json(&old), cutoff);
        let delete = self
            .writer
            .run(Queue::Other, input, move |(keys, cutoff), connection| {
                Box::pin(async move {
                    let delete = sqlx::query(text).bind(keys).bind(*cutoff);
                    Ok(delete.execute(connection).await?.rows_affected())
                })
            });
        Ok((delete.await?, next))
    }

    async fn prune_activities(
        &self,
        after: &ActivityCursor,
    ) -> Result<(u64, Option<Box<ActivityCursor>>), StoreError> {
        let find = sqlx::query(self.text(OLD_ACTIVITIES))
            .bind(&*after.app)
            .bind(&*after.user)
            .bind(&*after.device)
            .bind(&*after.kind)
            .bind(&*after.name)
            .bind(ROWS_PER_STEP);
        let page = self.read(async |connection| {
            let rows = find.fetch_all(connection).await?;
            rows.iter()
                .map(|row| {
                    Ok((
                        row::text(row, 0)?,
                        row::text(row, 1)?,
                        row::text(row, 2)?,
                        row::text(row, 3)?,
                        row::text(row, 4)?,
                        row.try_get::<Millis, _>(5)?,
                    ))
                })
                .collect::<sqlx::Result<Vec<_>>>()
        });
        let page = page.await?;
        let next = page
            .last()
            .filter(|_| page.len() == ROWS_PER_STEP as usize)
            .map(|(app, user, device, kind, name, _)| {
                Box::new(ActivityCursor {
                    app: app.clone(),
                    user: user.clone(),
                    device: device.clone(),
                    kind: kind.clone(),
                    name: name.clone(),
                })
            });
        let current = now();
        let old: Vec<_> = page
            .iter()
            .filter(|(_, _, _, _, _, expires_at)| *expires_at <= current)
            .map(|(app, user, device, kind, name, _)| {
                (&**app, &**user, &**device, &**kind, &**name)
            })
            .collect();
        if old.is_empty() {
            return Ok((0, next));
        }
        let text = self.text(DELETE_ACTIVITIES);
        let input = (to_json(&old), current);
        let delete = self
            .writer
            .run(Queue::Other, input, move |(keys, current), connection| {
                Box::pin(async move {
                    let delete = sqlx::query(text).bind(keys).bind(*current);
                    Ok(delete.execute(connection).await?.rows_affected())
                })
            });
        Ok((delete.await?, next))
    }

    async fn prune_socket_connections(
        &self,
        after: NodeId,
    ) -> Result<(u64, Option<NodeId>), StoreError> {
        let find = sqlx::query(self.text(OLD_SOCKET_CONNECTIONS))
            .bind(after)
            .bind(ROWS_PER_STEP);
        let nodes = self
            .read(async |connection| {
                let rows = find.fetch_all(connection).await?;
                rows.iter()
                    .map(|row| row.try_get::<NodeId, _>(0))
                    .collect::<sqlx::Result<Vec<_>>>()
            })
            .await?;
        let next = nodes
            .last()
            .copied()
            .filter(|_| nodes.len() == ROWS_PER_STEP as usize);
        let mut dead = nodes;
        dead.dedup();
        if dead.is_empty() {
            return Ok((0, next));
        }
        let text = self.text(DELETE_SOCKET_CONNECTIONS);
        let delete = self
            .writer
            .run(Queue::Other, to_json(&dead), move |nodes, connection| {
                Box::pin(async move {
                    let delete = sqlx::query(text).bind(nodes);
                    Ok(delete.execute(connection).await?.rows_affected())
                })
            });
        Ok((delete.await?, next))
    }

    /// Deletes the first rows of an index, or what they have, up to this value. Returns their number, and whether there are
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
