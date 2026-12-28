//! How much work waits until a node takes it. See "Telemetry" in the design decisions.

use std::{borrow::Cow, time::Duration};

use jiff::Timestamp;
use sqlx::AssertSqlSafe;

use super::{
    Store, StoreError, Worker, placeholders,
    row::{number, optional_timestamp},
};
use crate::model::DeliveryScope;

/// An event has a due time exactly while it is pending.
pub(super) const PENDING_EVENTS: &str = "SELECT COUNT(*) FROM events WHERE due_at IS NOT NULL";

const PENDING_EVENTS_OF_API_KEYS: &str = "SELECT api_key_id, COUNT(*) FROM events \
    WHERE due_at IS NOT NULL GROUP BY api_key_id ORDER BY api_key_id";

/// The work of a queue that is due, but that no node has taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueState {
    pub size: u64,
    /// How long the oldest work has been due. Zero for an empty queue.
    pub oldest_age: Duration,
}

impl Worker {
    /// The name of its queue, the attributes that tell it from others of this name, and the query
    /// for its [`QueueState`], which reads only the index. The query takes the time as `$1`, and
    /// then the values of the attributes, or the API keys of the deliveries.
    pub fn queue(&self) -> (&'static str, Vec<(&'static str, &str)>, Cow<'static, str>) {
        let (name, attributes, query): (_, Vec<(_, &str)>, _) = match self {
            // With both values of `check_requested`, the index can also search by `due_at`, which
            // comes after it.
            Self::Checks { bucket } => (
                "checks",
                vec![("bucket", bucket)],
                "SELECT COUNT(*) AS size, MIN(due_at) AS oldest FROM uploads \
                 WHERE due_at <= $1 AND bucket = $2 AND check_requested IN (0, 1)",
            ),
            Self::Jobs { bucket, class } => (
                "jobs",
                vec![("bucket", bucket), ("class", class.as_str())],
                "SELECT COUNT(*) AS size, MIN(due_at) AS oldest FROM jobs \
                 WHERE due_at <= $1 AND bucket = $2 AND class = $3",
            ),
            Self::Deletions { bucket } => (
                "deletions",
                vec![("bucket", bucket)],
                "SELECT COUNT(*) AS size, MIN(due_at) AS oldest FROM deletions \
                 WHERE due_at <= $1 AND bucket = $2",
            ),
            Self::Deliveries(DeliveryScope::All) => (
                "deliveries",
                vec![],
                "SELECT COUNT(*) AS size, MIN(due_at) AS oldest FROM events WHERE due_at <= $1",
            ),
            Self::Deliveries(DeliveryScope::ApiKeys(ids)) => {
                let query = format!(
                    "SELECT COUNT(*) AS size, MIN(due_at + 0) AS oldest FROM events \
                     WHERE due_at + 0 <= $1 AND api_key_id IN ({})",
                    placeholders(2, ids.len())
                );
                return ("deliveries", vec![], query.into());
            }
        };
        (name, attributes, query.into())
    }
}

impl Store {
    pub async fn queue_state(&self, worker: &Worker) -> Result<QueueState, StoreError> {
        let now = Timestamp::now();
        let (_, attributes, query) = worker.queue();
        let mut query = sqlx::query(AssertSqlSafe(query)).bind(now.as_millisecond());
        for (_, value) in attributes {
            query = query.bind(value);
        }
        if let Worker::Deliveries(scope) = worker {
            for api_key_id in scope.api_keys() {
                query = query.bind(api_key_id);
            }
        }
        let row = self
            .read(async |connection| query.fetch_one(connection).await)
            .await?;
        let oldest = optional_timestamp(&row, "oldest")?.unwrap_or(now);
        Ok(QueueState {
            size: number(&row, "size")?,
            oldest_age: now.duration_since(oldest).unsigned_abs(),
        })
    }

    /// Events that are not delivered yet, also those that are being sent or wait for another try.
    pub async fn pending_events(&self) -> Result<u64, StoreError> {
        let query = sqlx::query_scalar::<_, i64>(PENDING_EVENTS);
        let count = self
            .read(async |connection| query.fetch_one(connection).await)
            .await?;
        Ok(count.unsigned_abs())
    }

    /// The same events, counted for each API key.
    pub async fn pending_events_of_api_keys(&self) -> Result<Vec<(String, u64)>, StoreError> {
        let query = sqlx::query_as::<_, (String, i64)>(PENDING_EVENTS_OF_API_KEYS);
        let counts = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;
        let counts = counts.into_iter();
        Ok(counts
            .map(|(id, count)| (id, count.unsigned_abs()))
            .collect())
    }
}
