//! How much work waits until a node takes it. See "Telemetry" in the design decisions.

use std::time::Duration;

use jiff::Timestamp;

use super::{
    Store, StoreError, Worker,
    row::{number, optional_timestamp},
};

/// An event has a due time exactly while it is pending.
pub(super) const PENDING_EVENTS: &str = "SELECT COUNT(*) FROM events WHERE due_at IS NOT NULL";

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
    /// then the values of the attributes.
    pub fn queue(&self) -> (&'static str, Vec<(&'static str, &str)>, &'static str) {
        match self {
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
            Self::Deliveries => (
                "deliveries",
                vec![],
                "SELECT COUNT(*) AS size, MIN(due_at) AS oldest FROM events WHERE due_at <= $1",
            ),
        }
    }
}

impl Store {
    pub async fn queue_state(&self, worker: &Worker) -> Result<QueueState, StoreError> {
        let now = Timestamp::now();
        let (_, attributes, query) = worker.queue();
        let mut query = sqlx::query(query).bind(now.as_millisecond());
        for (_, value) in attributes {
            query = query.bind(value);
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
}
