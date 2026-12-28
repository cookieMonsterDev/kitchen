use std::{collections::BTreeSet, time::Duration};

use jiff::Timestamp;
use sqlx::{AnyConnection, AssertSqlSafe, Row};
use uuid::Uuid;

use super::{
    Lease, Leased, Queue, Store, StoreError, Worker,
    events::insert_events,
    row::{number, to_json},
    uploads::{COLUMNS, find_upload, upload_from_row, uploads_by_id},
};
use crate::model::{EventType, JobError, NewEvent, Rejection, Upload, UploadStatus};

/// Ends the waiting for a file. A running check loses its lease.
const CANCEL: &str = "UPDATE uploads SET status = 'rejected', rejection = $1, \
    finished_at = $2, deleted_at = $2, lease_token = NULL,";

/// Has the file deleted by a check, which an older node can do too. A check that was running may
/// still be joining parts until its lease ends.
const DELETE_FILE: &str = "deletes_file = 1, check_requested = 1, tries = 0, \
    due_at = CASE WHEN lease_token IS NULL THEN $2 ELSE due_at END";

/// The key of a kept file can have passed to another upload, after somebody else removed the file.
const DELETE_KEPT_FILE: &str = "UPDATE uploads SET deleted_at = $1, deletes_file = 1, \
    check_requested = 1, tries = 0, due_at = $1 \
    WHERE id = $2 AND is_file_kept = 1 AND holds_key = 1";

pub(super) const TAKE_DELETIONS: &str = "UPDATE deletions \
    SET lease_token = $1, due_at = $2, tries = tries + 1 \
    WHERE id IN (SELECT id FROM deletions WHERE bucket = $3 AND due_at <= $4 \
        ORDER BY due_at LIMIT $5) \
    RETURNING id, tries, is_reported";

/// The files of a completed upload that are to be deleted.
#[derive(Clone, Debug)]
pub struct Deletion {
    pub upload: Upload,
    /// Started since the last one that did not fail, including this one.
    pub tries: u32,
    /// The event was recorded. Only the original has to be deleted once more.
    pub is_reported: bool,
}

/// An upload after a request to delete it.
#[derive(Debug)]
pub struct DeletedUpload {
    pub upload: Upload,
    /// Whether its files are gone.
    pub is_done: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DeletionEnd {
    Recorded,
    /// An older node started a job again. The files have to be deleted once more.
    Repeated,
    LeaseLost,
}

/// Builds an event from the upload as it is then.
pub type UploadEvent = fn(EventType, &Upload) -> NewEvent;

impl Store {
    /// Cancels an upload of this API key, or plans the deletion of its files. Repeating it changes
    /// nothing.
    ///
    /// Deletes only files that are known to belong to the upload. That of an expired one was absent,
    /// and that of a rejected one is gone unless it was kept, so the key may have the file of
    /// somebody else.
    ///
    /// The lease is that of the jobs of all nodes.
    pub async fn delete_upload(
        &self,
        api_key_id: &str,
        id: &str,
        lease_duration: Duration,
        event: UploadEvent,
    ) -> Result<Option<DeletedUpload>, StoreError> {
        let ids = (api_key_id.to_owned(), id.to_owned());
        let (deleted, wanted, has_event) = self
            .writer
            .run(ids, move |(api_key_id, id), connection| {
                Box::pin(delete_upload(
                    connection,
                    api_key_id,
                    id,
                    lease_duration,
                    event,
                ))
            })
            .await?;
        if let Some(worker) = wanted {
            self.wake(&worker);
        }
        if has_event {
            self.wake_deliveries(api_key_id);
        }
        Ok(deleted)
    }

    /// Leases due deletions of a bucket, the longest waiting first, and counts a try for each.
    pub async fn take_deletions(
        &self,
        bucket: &str,
        limit: u32,
        lease_duration: Duration,
    ) -> Result<Vec<Leased<Deletion>>, StoreError> {
        self.writer
            .run(bucket.to_owned(), move |bucket, connection| {
                Box::pin(async move {
                    let now = Timestamp::now();
                    let token = Uuid::now_v7().simple().to_string();
                    let rows = sqlx::query(TAKE_DELETIONS)
                        .bind(&token)
                        .bind((now + lease_duration).as_millisecond())
                        .bind(bucket)
                        .bind(now.as_millisecond())
                        .bind(i64::from(limit))
                        .fetch_all(&mut *connection)
                        .await?;
                    let ids: BTreeSet<&str> = rows
                        .iter()
                        .map(|row| row.try_get("id"))
                        .collect::<sqlx::Result<_>>()?;
                    let mut uploads = uploads_by_id(connection, &ids).await?;
                    rows.iter()
                        .map(|row| {
                            let id: String = row.try_get("id")?;
                            let upload = uploads.remove(&id).ok_or(sqlx::Error::RowNotFound)?;
                            let item = Deletion {
                                upload,
                                tries: number(row, "tries")?,
                                is_reported: row.try_get::<i64, _>("is_reported")? == 1,
                            };
                            let lease = Lease {
                                queue: Queue::Deletions,
                                id,
                                token: token.clone(),
                            };
                            Ok(Leased { lease, item })
                        })
                        .collect()
                })
            })
            .await
    }

    /// Ends a deletion that failed. The next one keeps the count of its tries.
    pub async fn postpone_deletion(
        &self,
        lease: &Lease,
        at: Timestamp,
    ) -> Result<bool, StoreError> {
        self.set_due(lease, at, ", lease_token = NULL").await
    }

    /// Records that the files are gone, with the event unless it was recorded before. The original
    /// is deleted once more at `next_deletion_at`, if given.
    pub async fn end_deletion(
        &self,
        lease: &Lease,
        event: Option<NewEvent>,
        next_deletion_at: Option<Timestamp>,
        lease_duration: Duration,
    ) -> Result<DeletionEnd, StoreError> {
        let input = (lease.clone(), event);
        let (end, api_key_id) = self
            .writer
            .run(input, move |(lease, event), connection| {
                Box::pin(end_deletion(
                    connection,
                    lease,
                    event.as_ref(),
                    next_deletion_at,
                    lease_duration,
                ))
            })
            .await?;
        if let Some(api_key_id) = api_key_id {
            self.wake_deliveries(&api_key_id);
        }
        Ok(end)
    }
}

/// Also returns the worker for the file, if it has something to do, and whether there is an event.
async fn delete_upload(
    connection: &mut AnyConnection,
    api_key_id: &str,
    id: &str,
    lease_duration: Duration,
    event: UploadEvent,
) -> sqlx::Result<(Option<DeletedUpload>, Option<Worker>, bool)> {
    let Some(upload) = find_upload(connection, api_key_id, id).await? else {
        return Ok((None, None, false));
    };
    if upload.deleted_at.is_some() {
        let is_done = has_no_deletion(connection, &upload).await?;
        return Ok((Some(DeletedUpload { upload, is_done }), None, false));
    }

    let now = Timestamp::now();
    let bucket = upload.bucket;
    let has_event = matches!(upload.status, UploadStatus::Pending | UploadStatus::Expired);
    let (upload, is_done, wanted) = match upload.status {
        UploadStatus::Pending => {
            let upload = cancel(connection, id, DELETE_FILE, now, event).await?;
            (upload, false, Some(Worker::Checks { bucket }))
        }
        UploadStatus::Expired => {
            let changes = "check_requested = 0, due_at = NULL";
            let upload = cancel(connection, id, changes, now, event).await?;
            (upload, true, None)
        }
        UploadStatus::Rejected => {
            let query = format!("{DELETE_KEPT_FILE} RETURNING {COLUMNS}");
            let row = sqlx::query(AssertSqlSafe(query))
                .bind(now.as_millisecond())
                .bind(id)
                .fetch_optional(&mut *connection)
                .await?;
            if let Some(row) = row {
                (
                    upload_from_row(&row)?,
                    false,
                    Some(Worker::Checks { bucket }),
                )
            } else {
                let upload = record_request(connection, id, now).await?;
                let is_done = has_no_deletion(connection, &upload).await?;
                (upload, is_done, None)
            }
        }
        UploadStatus::Completed => {
            let upload = record_request(connection, id, now).await?;
            let jobs_end_at = cancel_jobs(connection, id, now, lease_duration).await?;
            sqlx::query(
                "INSERT INTO deletions (id, bucket, due_at, tries, is_reported) \
                 VALUES ($1, $2, $3, 0, 0)",
            )
            .bind(id)
            .bind(&bucket)
            .bind(jobs_end_at.unwrap_or(now).as_millisecond())
            .execute(connection)
            .await?;
            (upload, false, Some(Worker::Deletions { bucket }))
        }
    };
    let deleted = DeletedUpload { upload, is_done };
    Ok((Some(deleted), wanted, has_event))
}

async fn cancel(
    connection: &mut AnyConnection,
    id: &str,
    changes: &str,
    now: Timestamp,
    event: UploadEvent,
) -> sqlx::Result<Upload> {
    let query = format!("{CANCEL} {changes} WHERE id = $3 RETURNING {COLUMNS}");
    let row = sqlx::query(AssertSqlSafe(query))
        .bind(to_json(&Rejection::cancelled()))
        .bind(now.as_millisecond())
        .bind(id)
        .fetch_one(&mut *connection)
        .await?;
    let upload = upload_from_row(&row)?;
    let event = event(EventType::UploadRejected, &upload);
    insert_events(connection, id, &[event]).await?;
    Ok(upload)
}

async fn record_request(
    connection: &mut AnyConnection,
    id: &str,
    now: Timestamp,
) -> sqlx::Result<Upload> {
    let query = format!("UPDATE uploads SET deleted_at = $1 WHERE id = $2 RETURNING {COLUMNS}");
    let row = sqlx::query(AssertSqlSafe(query))
        .bind(now.as_millisecond())
        .bind(id)
        .fetch_one(connection)
        .await?;
    upload_from_row(&row)
}

/// Whether nothing is left to delete, except for a file that a client may store again.
async fn has_no_deletion(connection: &mut AnyConnection, upload: &Upload) -> sqlx::Result<bool> {
    let query = if upload.status == UploadStatus::Completed {
        "SELECT id FROM deletions WHERE id = $1 AND is_reported = 0"
    } else {
        "SELECT id FROM uploads WHERE id = $1 AND deletes_file = 1"
    };
    let query = sqlx::query(query).bind(&upload.id);
    Ok(query.fetch_optional(connection).await?.is_none())
}

/// Fails the jobs that have not ended. Returns when the last of them can no longer store outputs,
/// or `None` if there was none.
async fn cancel_jobs(
    connection: &mut AnyConnection,
    upload_id: &str,
    now: Timestamp,
    lease_duration: Duration,
) -> sqlx::Result<Option<Timestamp>> {
    let lease_tokens: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT lease_token FROM jobs WHERE upload_id = $1 AND status = 'pending'",
    )
    .bind(upload_id)
    .fetch_all(&mut *connection)
    .await?;
    if lease_tokens.is_empty() {
        return Ok(None);
    }
    let error = JobError {
        code: "upload_deleted".to_owned(),
        message: "the upload was deleted".to_owned(),
    };
    sqlx::query(
        "UPDATE jobs SET status = 'failed', error = $1, finished_at = $2, due_at = NULL, \
         lease_token = NULL WHERE upload_id = $3 AND status = 'pending'",
    )
    .bind(to_json(&error))
    .bind(now.as_millisecond())
    .bind(upload_id)
    .execute(connection)
    .await?;
    // A running job stops at its next renewal, long before a whole lease has passed. The end of its
    // lease says nothing: it may be over already, when the node had lost the database.
    let is_running = lease_tokens.iter().any(Option::is_some);
    Ok(Some(if is_running {
        now + lease_duration
    } else {
        now
    }))
}

/// Also returns what [`insert_events`] returns.
async fn end_deletion(
    connection: &mut AnyConnection,
    lease: &Lease,
    event: Option<&NewEvent>,
    next_deletion_at: Option<Timestamp>,
    lease_duration: Duration,
) -> sqlx::Result<(DeletionEnd, Option<String>)> {
    let held = sqlx::query("SELECT id FROM deletions WHERE id = $1 AND lease_token = $2")
        .bind(&lease.id)
        .bind(&lease.token)
        .fetch_optional(&mut *connection)
        .await?;
    if held.is_none() {
        return Ok((DeletionEnd::LeaseLost, None));
    }
    let mut api_key_id = None;
    if let Some(event) = event {
        // This version starts no job of a deleted upload, but an older node does.
        let now = Timestamp::now();
        if let Some(jobs_end_at) = cancel_jobs(connection, &lease.id, now, lease_duration).await? {
            sqlx::query(
                "UPDATE deletions SET due_at = $1, tries = 0, lease_token = NULL WHERE id = $2",
            )
            .bind(jobs_end_at.as_millisecond())
            .bind(&lease.id)
            .execute(connection)
            .await?;
            return Ok((DeletionEnd::Repeated, None));
        }
        api_key_id = insert_events(connection, &lease.id, std::slice::from_ref(event)).await?;
    }
    let query = match next_deletion_at {
        Some(at) => sqlx::query(
            "UPDATE deletions SET due_at = $2, is_reported = 1, tries = 0, lease_token = NULL \
             WHERE id = $1",
        )
        .bind(&lease.id)
        .bind(at.as_millisecond()),
        None => sqlx::query("DELETE FROM deletions WHERE id = $1").bind(&lease.id),
    };
    query.execute(connection).await?;
    Ok((DeletionEnd::Recorded, api_key_id))
}
