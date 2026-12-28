//! Deletes the records of what ended long ago. "Retention" in the design decisions says what has to
//! stay.

use std::time::Duration;

use jiff::Timestamp;
use sqlx::{Any, AnyConnection, AssertSqlSafe, Row, any::AnyArguments, query::Query};
use uuid::Uuid;

use super::{Lease, Queue, Store, StoreError, placeholders, uploads::OWNS_NO_REJECTED_FILE};
use crate::model::{EventStatus, UploadStatus, first_id_at};

/// Time from the end of a round of pruning to the next one, whichever node runs it.
pub const ROUND_INTERVAL: Duration = Duration::from_hours(24);

/// Most uploads or events that one search looks at.
pub const PAGE: usize = 100;

/// Most rows that one transaction deletes, so that other writes hardly wait. An upload mostly has four,
/// but one that was processed often has any number.
pub const MAX_ROWS: u64 = 200;

/// Whether an event has ended and was created before `$1`. There is no column for its end.
const OLD_EVENT: &str = "due_at IS NULL AND lease_token IS NULL AND created_at < $1";

/// Whether nothing has happened to an upload since `$1`, and nothing can happen to it by itself, apart
/// from its events. The row of a rejected file that the bucket kept says whose file that is.
fn old_without_events() -> String {
    format!(
        "due_at IS NULL AND lease_token IS NULL AND deletes_file = 0 \
         AND finished_at < $1 AND checks_end_at < $1 AND COALESCE(deleted_at, 0) < $1 \
         AND {OWNS_NO_REJECTED_FILE} \
         AND NOT EXISTS (SELECT 1 FROM deletions WHERE deletions.id = uploads.id) \
         AND NOT EXISTS (SELECT 1 FROM jobs WHERE upload_id = uploads.id \
             AND (jobs.status NOT IN ('completed', 'failed') OR jobs.due_at IS NOT NULL \
                 OR jobs.lease_token IS NOT NULL OR jobs.finished_at >= $1))"
    )
}

/// The same for the events of an upload.
const HAS_OLD_EVENTS: &str = "NOT EXISTS (SELECT 1 FROM events WHERE upload_id = uploads.id \
    AND (events.status NOT IN ('delivered', 'failed') OR events.due_at IS NOT NULL \
        OR events.lease_token IS NOT NULL OR events.created_at >= $1))";

fn old_upload() -> String {
    format!("{} AND {HAS_OLD_EVENTS}", old_without_events())
}

/// The number of rows of an upload. Counts no more of a table than it takes to see that they are too
/// many for one transaction.
fn rows_of_upload() -> String {
    let enough = MAX_ROWS + 1;
    ["events", "jobs", "process_requests"]
        .iter()
        .fold("1".to_owned(), |sum, table| {
            format!(
                "{sum} + (SELECT COUNT(*) FROM (SELECT 1 FROM {table} \
                 WHERE upload_id = uploads.id LIMIT {enough}) AS counted)"
            )
        })
}

/// The upload `$1`, if [`Store::detach_upload`] was there before.
const DETACHED_UPLOAD: &str = "(SELECT id FROM uploads WHERE id = $1 AND api_key_id = id)";

/// Records that can be old: those with a status that is an end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Records {
    Events(EventStatus),
    /// With their jobs, events and requests to process them.
    Uploads(UploadStatus),
}

impl Records {
    fn table(self) -> &'static str {
        match self {
            Self::Events(_) => "events",
            Self::Uploads(_) => "uploads",
        }
    }

    fn status(self) -> &'static str {
        match self {
            Self::Events(status) => status.as_str(),
            Self::Uploads(status) => status.as_str(),
        }
    }

    fn is_old(self) -> String {
        match self {
            Self::Events(_) => OLD_EVENT.to_owned(),
            Self::Uploads(_) => old_upload(),
        }
    }

    /// The number of rows if the record can go, and otherwise `NULL`.
    fn old_rows(self) -> String {
        match self {
            Self::Events(_) => format!("CASE WHEN {OLD_EVENT} THEN 1 END"),
            Self::Uploads(_) => {
                let (is_old, rows) = (old_without_events(), rows_of_upload());
                format!(
                    "CASE WHEN {is_old} AND ({rows} > {MAX_ROWS} OR {HAS_OLD_EVENTS}) THEN {rows} END"
                )
            }
        }
    }

    fn first_id_at(self, time: Timestamp) -> String {
        let prefix = match self {
            Self::Events(_) => "evt",
            Self::Uploads(_) => "upl",
        };
        first_id_at(prefix, time)
    }

    /// Looks at the next records of an API key that were created before a time. It takes the time as
    /// `$1`, and then the API key, the status, and the IDs between which the records are.
    pub(super) fn find(self) -> String {
        let (table, old_rows) = (self.table(), self.old_rows());
        // The index has all that the inner search needs, so the planner of the database cannot choose to
        // go through the rows of other API keys. It also ends by itself: the conditions are then for a
        // few rows, and not a reason to read all jobs and events at once.
        format!(
            "SELECT id, {old_rows} AS old_rows FROM {table} WHERE id IN \
             (SELECT id FROM (SELECT id FROM {table} \
                 WHERE api_key_id = $2 AND status = $3 AND id > $4 AND id < $5 \
                 ORDER BY id LIMIT {PAGE}) AS next) ORDER BY id"
        )
    }
}

/// Records to delete in one transaction.
#[derive(Debug, Default)]
pub struct Batch {
    pub ids: Vec<String>,
    /// Those of the records and of all that goes with them. More than [`MAX_ROWS`] only for a single
    /// upload, whose events nobody has looked at yet.
    pub rows: u64,
}

/// The result of one look at the records of an API key.
#[derive(Debug, Default)]
pub struct OldRecords {
    /// Those that can be deleted.
    pub batches: Vec<Batch>,
    /// The last ID that was looked at, or `None` when there are no more.
    pub last: Option<String>,
}

impl Store {
    /// Leases the search for old records if it is due. One node at a time does it.
    ///
    /// A time that no round sets comes from a clock that was wrong, and would stop the search until
    /// then. It has some room, because the clocks of two nodes differ a little.
    pub async fn take_pruning(
        &self,
        lease_duration: Duration,
    ) -> Result<Option<Lease>, StoreError> {
        self.writer
            .run((), move |(), connection| {
                Box::pin(async move {
                    let now = Timestamp::now();
                    let token = Uuid::now_v7().simple().to_string();
                    let id: Option<String> = sqlx::query_scalar(
                        "UPDATE pruning SET lease_token = $1, due_at = $2 \
                         WHERE due_at <= $3 OR due_at > $4 RETURNING id",
                    )
                    .bind(&token)
                    .bind((now + lease_duration).as_millisecond())
                    .bind(now.as_millisecond())
                    .bind((now + 2 * ROUND_INTERVAL).as_millisecond())
                    .fetch_optional(connection)
                    .await?;
                    Ok(id.map(|id| Lease {
                        queue: Queue::Pruning,
                        id,
                        token,
                    }))
                })
            })
            .await
    }

    /// Ends the search. The next one starts at this time.
    pub async fn end_pruning(&self, lease: &Lease, next: Timestamp) -> Result<bool, StoreError> {
        self.set_due(lease, next, ", lease_token = NULL").await
    }

    /// The API key with uploads that follows this one, also when it is not configured any more.
    pub async fn next_api_key(&self, after: &str) -> Result<Option<String>, StoreError> {
        let query = "SELECT MIN(api_key_id) FROM uploads WHERE api_key_id > $1";
        let query = sqlx::query_scalar(query).bind(after);
        self.read(async |connection| query.fetch_one(connection).await)
            .await
    }

    /// Looks at the next records of an API key after this ID, the oldest first. Those to which
    /// something happened since `cutoff` are not old.
    pub async fn find_old(
        &self,
        api_key_id: &str,
        records: Records,
        cutoff: Timestamp,
        after: &str,
    ) -> Result<OldRecords, StoreError> {
        let query = sqlx::query(AssertSqlSafe(records.find()))
            .bind(cutoff.as_millisecond())
            .bind(api_key_id)
            .bind(records.status())
            .bind(after)
            .bind(records.first_id_at(cutoff));
        let rows = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;
        let mut found = OldRecords::default();
        for row in rows {
            let id: String = row.try_get("id")?;
            if let Some(rows) = row.try_get::<Option<i64>, _>("old_rows")? {
                let rows = rows as u64;
                match found.batches.last_mut() {
                    Some(batch) if batch.rows + rows <= MAX_ROWS => {
                        batch.ids.push(id.clone());
                        batch.rows += rows;
                    }
                    _ => found.batches.push(Batch {
                        ids: vec![id.clone()],
                        rows,
                    }),
                }
            }
            found.last = Some(id);
        }
        Ok(found)
    }

    /// Whether an upload can be deleted. With many events, this takes too long to find it out only in
    /// a transaction, where all other writes wait.
    pub async fn is_old_upload(
        &self,
        id: &str,
        status: UploadStatus,
        cutoff: Timestamp,
    ) -> Result<bool, StoreError> {
        let query = format!(
            "SELECT id FROM uploads WHERE {} AND status = $2 AND id = $3",
            old_upload()
        );
        let query = sqlx::query(AssertSqlSafe(query))
            .bind(cutoff.as_millisecond())
            .bind(status.as_str())
            .bind(id);
        let row = self.read(async |connection| query.fetch_optional(connection).await);
        Ok(row.await?.is_some())
    }

    /// Takes an old upload away from its API key, so that no request finds it any more, and returns
    /// whether it was still old. Its rows can then go in several transactions. Otherwise a request to
    /// process it, whose idempotency key is deleted before the upload, would run again.
    ///
    /// No API key has the ID of an upload, and the next round finds this one like any other.
    pub async fn detach_upload(
        &self,
        id: &str,
        status: UploadStatus,
        cutoff: Timestamp,
    ) -> Result<bool, StoreError> {
        self.writer
            .run(id.to_owned(), move |id, connection| {
                Box::pin(async move {
                    let query = format!(
                        "UPDATE uploads SET api_key_id = id WHERE {} AND status = $2 AND id = $3",
                        old_upload()
                    );
                    let detached = sqlx::query(AssertSqlSafe(query))
                        .bind(cutoff.as_millisecond())
                        .bind(status.as_str())
                        .bind(id)
                        .execute(connection)
                        .await?;
                    Ok(detached.rows_affected() == 1)
                })
            })
            .await
    }

    /// Deletes up to [`MAX_ROWS`] events and requests of a detached upload, and returns their number.
    /// Each step tests again that the upload is detached and its events are over.
    pub async fn prune_rows_of_detached(
        &self,
        id: &str,
        cutoff: Timestamp,
    ) -> Result<u64, StoreError> {
        self.writer
            .run(id.to_owned(), move |id, connection| {
                Box::pin(async move {
                    let events = sqlx::query(AssertSqlSafe(delete_events_of_detached()))
                        .bind(id)
                        .bind(cutoff.as_millisecond())
                        .bind(MAX_ROWS as i64)
                        .execute(&mut *connection)
                        .await?
                        .rows_affected();
                    let requests = sqlx::query(AssertSqlSafe(delete_requests_of_detached()))
                        .bind(id)
                        .bind((MAX_ROWS - events) as i64)
                        .execute(connection)
                        .await?
                        .rows_affected();
                    Ok(events + requests)
                })
            })
            .await
    }

    /// Deletes the records with these IDs that are still old, and returns their number. The jobs and
    /// events of an upload do not count.
    pub async fn prune(
        &self,
        records: Records,
        cutoff: Timestamp,
        ids: Vec<String>,
    ) -> Result<u64, StoreError> {
        self.writer
            .run(ids, move |ids, connection| {
                Box::pin(prune(connection, records, cutoff, ids))
            })
            .await
    }
}

pub(super) fn delete_events_of_detached() -> String {
    format!(
        "DELETE FROM events WHERE id IN (SELECT id FROM events \
             WHERE upload_id = {DETACHED_UPLOAD} AND status IN ('delivered', 'failed') \
             AND due_at IS NULL AND lease_token IS NULL AND created_at < $2 LIMIT $3)"
    )
}

pub(super) fn delete_requests_of_detached() -> String {
    format!(
        "DELETE FROM process_requests WHERE (api_key_id, idempotency_key) IN \
             (SELECT api_key_id, idempotency_key FROM process_requests \
                 WHERE upload_id = {DETACHED_UPLOAD} LIMIT $2)"
    )
}

async fn prune(
    connection: &mut AnyConnection,
    records: Records,
    cutoff: Timestamp,
    ids: &[String],
) -> sqlx::Result<u64> {
    // Something can have happened to them since they were found. Nobody else writes from here on.
    let query = format!(
        "SELECT id FROM {} WHERE {} AND status = $2 AND id IN ({})",
        records.table(),
        records.is_old(),
        placeholders(3, ids.len())
    );
    let mut query = sqlx::query_scalar(AssertSqlSafe(query))
        .persistent(false)
        .bind(cutoff.as_millisecond())
        .bind(records.status());
    for id in ids {
        query = query.bind(id);
    }
    let old: Vec<String> = query.fetch_all(&mut *connection).await?;
    if old.is_empty() {
        return Ok(0);
    }
    if records == Records::Uploads(UploadStatus::Completed) {
        let used = "INSERT INTO used_keys (bucket, key) SELECT bucket, key FROM uploads WHERE id";
        with_ids(used, " ON CONFLICT DO NOTHING", &old, connection).await?;
    }
    if let Records::Uploads(_) = records {
        for table in ["events", "jobs", "process_requests"] {
            let delete = format!("DELETE FROM {table} WHERE upload_id");
            with_ids(&delete, "", &old, connection).await?;
        }
    }
    with_ids(
        &format!("DELETE FROM {} WHERE id", records.table()),
        "",
        &old,
        connection,
    )
    .await
}

/// Runs `{start} IN (…){end}` with these IDs, and returns the number of rows that it changed.
async fn with_ids(
    start: &str,
    end: &str,
    ids: &[String],
    connection: &mut AnyConnection,
) -> sqlx::Result<u64> {
    let query = format!("{start} IN ({}){end}", placeholders(1, ids.len()));
    // Each number of IDs is a statement of its own.
    let query = sqlx::query(AssertSqlSafe(query)).persistent(false);
    let query = ids
        .iter()
        .fold(query, |query: Query<'_, Any, AnyArguments>, id| {
            query.bind(id)
        });
    Ok(query.execute(connection).await?.rows_affected())
}
