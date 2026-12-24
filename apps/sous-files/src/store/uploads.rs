use std::time::Duration;

use jiff::Timestamp;
use sqlx::{AssertSqlSafe, Row, SqliteConnection, sqlite::SqliteRow, types::Json};
use uuid::Uuid;

use super::{
    Lease, Leased, Queue, Store, StoreError,
    events::{events_of, insert_events},
    jobs::{insert_jobs, jobs_of},
    row::{decode, optional_timestamp, timestamp},
};
use crate::model::{
    Event, File, Job, NewEvent, NewJob, NewUpload, Rejection, Upload, UploadStatus,
};

const COLUMNS: &str = "id, bucket, object_key, content_type, size, \
    checksum_sha256, owner, external_id, recipe, metadata, multipart, traceparent, status, \
    created_at, expires_at, checks_end_at, tries, file, rejection, finished_at";

/// Asks for a check now, at `$1`. The lease of a running check stays; it ends with another
/// check.
pub(super) const REQUEST_CHECK: &str = "UPDATE uploads SET check_requested = 1, \
    due_at = CASE WHEN lease_token IS NULL THEN $1 ELSE due_at END \
    WHERE holds_key = 1 AND status IN ('pending', 'expired')";

/// `$2` is the bucket, `$3` a JSON array of keys.
pub(super) const OF_KEYS: &str =
    "AND bucket = $2 AND object_key IN (SELECT value FROM json_each($3))";

/// Most uploads one API key and one of its owners may have waiting for a file.
#[derive(Clone, Copy, Debug)]
pub struct WaitingLimits {
    pub per_api_key: u32,
    pub per_owner: u32,
}

#[derive(Debug)]
pub enum CreateOutcome {
    Created(Box<Upload>),
    /// The request was made before.
    Repeated(Box<Upload>),
    /// The idempotency key belongs to a different request.
    IdempotencyConflict,
    /// Another upload holds the bucket key.
    KeyTaken,
    TooManyWaiting,
}

#[derive(Debug)]
pub enum IdempotencyLookup {
    Unused,
    Repeated(Box<Upload>),
    Conflict,
}

#[derive(Debug)]
pub struct UploadDetails {
    pub upload: Upload,
    pub jobs: Vec<Job>,
    pub events: Vec<Event>,
}

/// Which due checks to take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckReason {
    Signal,
    Schedule,
}

/// When to look at an upload again after a check.
#[derive(Clone, Copy)]
enum NextCheck {
    /// At this time, or at once when a signal arrived during the check.
    OrSignal(Option<Timestamp>),
    /// At this time only, because the upload no longer waits for a file.
    Only(Option<Timestamp>),
    /// Now, like a check that a signal asks for.
    AtOnce,
}

/// What to record at the end of a check.
struct CheckEnd {
    /// Of the upload. `$5` is `json`.
    changes: &'static str,
    next_check: NextCheck,
    json: Option<String>,
    jobs: Vec<NewJob>,
    /// Not empty when the upload finished.
    events: Vec<NewEvent>,
}

impl CheckEnd {
    fn new(changes: &'static str, next_check: NextCheck) -> Self {
        Self {
            changes,
            next_check,
            json: None,
            jobs: vec![],
            events: vec![],
        }
    }
}

impl Store {
    pub async fn find_repeated_request(
        &self,
        api_key_id: &str,
        idempotency_key: &str,
        request_hash: &str,
    ) -> Result<IdempotencyLookup, StoreError> {
        let mut connection = self.reader.acquire().await?;
        let lookup =
            find_repeated_request(&mut connection, api_key_id, idempotency_key, request_hash);
        Ok(lookup.await?)
    }

    /// Records an upload. A key held by an expired upload, or by a rejected one whose file
    /// is gone, passes to the new upload.
    pub async fn create_upload(
        &self,
        upload: NewUpload,
        limits: WaitingLimits,
    ) -> Result<CreateOutcome, StoreError> {
        self.writer
            .run(upload, move |upload, connection| {
                Box::pin(create_upload(connection, upload, limits))
            })
            .await
    }

    /// Returns an upload of this API key with its jobs and events, oldest first.
    pub async fn upload(
        &self,
        api_key_id: &str,
        id: &str,
    ) -> Result<Option<UploadDetails>, StoreError> {
        // All reads see the same moment, so a completed job comes with its media details.
        let mut snapshot = self.reader.begin().await?;
        let Some(upload) = find_upload(&mut snapshot, api_key_id, id).await? else {
            return Ok(None);
        };
        // A waiting upload has neither, and most reads are of waiting uploads.
        let (jobs, events) = match upload.status {
            UploadStatus::Pending => (Vec::new(), Vec::new()),
            _ => (
                jobs_of(&mut snapshot, id).await?,
                events_of(&mut snapshot, id).await?,
            ),
        };
        Ok(Some(UploadDetails {
            upload,
            jobs,
            events,
        }))
    }

    /// Asks for a check now. An upload that needs none is returned unchanged.
    pub async fn request_check(
        &self,
        api_key_id: &str,
        id: &str,
    ) -> Result<Option<Upload>, StoreError> {
        let ids = (api_key_id.to_owned(), id.to_owned());
        let upload = self
            .writer
            .run(ids, |(api_key_id, id), connection| {
                Box::pin(async move {
                    let updated = sqlx::query(AssertSqlSafe(format!(
                        "{REQUEST_CHECK} AND id = $2 AND api_key_id = $3 RETURNING {COLUMNS}",
                    )))
                    .bind(Timestamp::now().as_millisecond())
                    .bind(id)
                    .bind(api_key_id)
                    .fetch_optional(&mut *connection)
                    .await?;
                    match updated {
                        Some(row) => upload_from_row(&row).map(Some),
                        None => find_upload(connection, api_key_id, id).await,
                    }
                })
            })
            .await?;
        if upload.is_some() {
            self.checks_wanted.notify_waiters();
        }
        Ok(upload)
    }

    /// Asks for a check now of each upload that holds one of these keys and can need one.
    pub async fn request_checks(&self, bucket: &str, keys: Vec<String>) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let requested = self
            .writer
            .run(
                (bucket.to_owned(), to_json(&keys)),
                |(bucket, keys), connection| {
                    Box::pin(async move {
                        let updated =
                            sqlx::query(AssertSqlSafe(format!("{REQUEST_CHECK} {OF_KEYS}")))
                                .bind(Timestamp::now().as_millisecond())
                                .bind(bucket)
                                .bind(keys)
                                .execute(connection)
                                .await?;
                        Ok(updated.rows_affected())
                    })
                },
            )
            .await?;
        if requested > 0 {
            self.checks_wanted.notify_waiters();
        }
        Ok(())
    }

    /// Counts the uploads of each bucket that still need a check or a job.
    pub async fn unfinished_uploads(&self) -> Result<Vec<(String, u32)>, StoreError> {
        let query = "SELECT bucket, COUNT(*) FROM ( \
                SELECT bucket, id FROM uploads WHERE due_at IS NOT NULL \
                UNION SELECT bucket, upload_id FROM jobs WHERE due_at IS NOT NULL) \
            GROUP BY bucket";
        Ok(sqlx::query_as(query).fetch_all(&self.reader).await?)
    }

    /// Leases due checks of a bucket, the longest waiting first, and counts a try for each.
    /// This includes rejected uploads whose file is to be deleted.
    pub async fn take_checks(
        &self,
        bucket: &str,
        reason: CheckReason,
        limit: u32,
        lease_duration: Duration,
    ) -> Result<Vec<Leased<Upload>>, StoreError> {
        self.writer
            .run(bucket.to_owned(), move |bucket, connection| {
                Box::pin(async move {
                    let now = Timestamp::now();
                    let token = Uuid::now_v7().simple().to_string();
                    let rows = sqlx::query(AssertSqlSafe(format!(
                        "UPDATE uploads SET lease_token = $4, due_at = $5, \
                         check_requested = 0, tries = tries + 1 \
                         WHERE id IN (SELECT id FROM uploads \
                             WHERE bucket = $6 AND check_requested = $1 AND due_at <= $2 \
                             ORDER BY due_at LIMIT $3) \
                         RETURNING {COLUMNS}"
                    )))
                    .bind(reason == CheckReason::Signal)
                    .bind(now.as_millisecond())
                    .bind(limit)
                    .bind(&token)
                    .bind((now + lease_duration).as_millisecond())
                    .bind(bucket)
                    .fetch_all(connection)
                    .await?;
                    rows.iter()
                        .map(|row| {
                            let item = upload_from_row(row)?;
                            let lease = Lease {
                                queue: Queue::Checks,
                                id: item.id.clone(),
                                token: token.clone(),
                            };
                            Ok(Leased { lease, item })
                        })
                        .collect()
                })
            })
            .await
    }

    /// Ends a check that found no file. The next one runs at `next_check_at`, or at once
    /// when a signal arrived meanwhile. `None` waits for a signal.
    pub async fn postpone_check(
        &self,
        lease: &Lease,
        next_check_at: Option<Timestamp>,
    ) -> Result<bool, StoreError> {
        let next_check = NextCheck::OrSignal(next_check_at);
        self.end_check(lease, CheckEnd::new("tries = 0,", next_check))
            .await
    }

    /// Ends a check that got no answer, like [`Store::postpone_check`], but keeps the count
    /// of its tries.
    pub async fn retry_check(
        &self,
        lease: &Lease,
        next_check_at: Option<Timestamp>,
    ) -> Result<bool, StoreError> {
        let next_check = NextCheck::OrSignal(next_check_at);
        self.end_check(lease, CheckEnd::new("", next_check)).await
    }

    /// Ends the waiting for a file. A later signal still leads to one more check.
    pub async fn expire_upload(&self, lease: &Lease, event: NewEvent) -> Result<bool, StoreError> {
        let end = CheckEnd {
            events: vec![event],
            ..CheckEnd::new("status = 'expired', tries = 0,", NextCheck::OrSignal(None))
        };
        self.end_check(lease, end).await
    }

    /// Records a verified file together with the jobs to run on it.
    pub async fn complete_upload(
        &self,
        lease: &Lease,
        file: &File,
        jobs: Vec<NewJob>,
        events: Vec<NewEvent>,
    ) -> Result<bool, StoreError> {
        let end = CheckEnd {
            json: Some(to_json(file)),
            jobs,
            events,
            ..CheckEnd::new("status = 'completed', file = $5,", NextCheck::Only(None))
        };
        self.end_check(lease, end).await
    }

    /// Records a rejection. With `deletes_file` the upload is due again at once, for the
    /// deletion of its file, which keeps the key from others.
    pub async fn reject_upload(
        &self,
        lease: &Lease,
        rejection: &Rejection,
        deletes_file: bool,
        event: NewEvent,
    ) -> Result<bool, StoreError> {
        let (changes, next_check) = if deletes_file {
            let changes = "status = 'rejected', rejection = $5, deletes_file = 1, tries = 0,";
            (changes, NextCheck::AtOnce)
        } else {
            let changes = "status = 'rejected', rejection = $5,";
            (changes, NextCheck::Only(None))
        };
        let end = CheckEnd {
            json: Some(to_json(rejection)),
            events: vec![event],
            ..CheckEnd::new(changes, next_check)
        };
        let is_recorded = self.end_check(lease, end).await?;
        self.checks_wanted.notify_waiters();
        Ok(is_recorded)
    }

    /// Reports that a rejected file is gone and schedules the next deletion, if any.
    pub async fn finish_deletion(
        &self,
        lease: &Lease,
        next_deletion_at: Option<Timestamp>,
    ) -> Result<bool, StoreError> {
        let next_check = NextCheck::Only(next_deletion_at);
        self.end_check(
            lease,
            CheckEnd::new("deletes_file = 0, tries = 0,", next_check),
        )
        .await
    }

    /// Records the end of a check and ends the lease in one transaction. Returns `false`,
    /// having changed nothing, when the lease was lost.
    async fn end_check(&self, lease: &Lease, end: CheckEnd) -> Result<bool, StoreError> {
        let CheckEnd {
            changes,
            next_check,
            json,
            jobs,
            events,
        } = end;
        let has_jobs = !jobs.is_empty();
        let has_events = !events.is_empty();
        let input = (lease.clone(), json, jobs, events);
        let is_ended = self
            .writer
            .run(input, move |(lease, json, jobs, events), connection| {
                Box::pin(async move {
                    let now = Timestamp::now().as_millisecond();
                    let finished_at = if events.is_empty() {
                        ""
                    } else {
                        "finished_at = $1,"
                    };
                    let (due_at, next_check_at) = match next_check {
                        NextCheck::OrSignal(at) => {
                            ("CASE WHEN check_requested = 1 THEN $1 ELSE $2 END", at)
                        }
                        NextCheck::Only(at) => ("$2, check_requested = 0", at),
                        NextCheck::AtOnce => ("$1, check_requested = 1", None),
                    };
                    let query = AssertSqlSafe(format!(
                        "UPDATE uploads SET {changes} {finished_at} lease_token = NULL, \
                         due_at = {due_at} WHERE id = $3 AND lease_token = $4"
                    ));
                    let mut query = sqlx::query(query)
                        .bind(now)
                        .bind(next_check_at.map(Timestamp::as_millisecond))
                        .bind(&lease.id)
                        .bind(&lease.token);
                    if let Some(json) = json {
                        query = query.bind(json);
                    }
                    let updated = query.execute(&mut *connection).await?;
                    if updated.rows_affected() == 0 {
                        return Ok(false);
                    }
                    insert_jobs(connection, &lease.id, jobs).await?;
                    insert_events(connection, &lease.id, events).await?;
                    Ok(true)
                })
            })
            .await?;
        if has_jobs {
            self.jobs_wanted.notify_waiters();
        }
        if has_events {
            self.deliveries_wanted.notify_waiters();
        }
        Ok(is_ended)
    }
}

async fn create_upload(
    connection: &mut SqliteConnection,
    upload: &NewUpload,
    limits: WaitingLimits,
) -> sqlx::Result<CreateOutcome> {
    // The caller looked this up before, but the same request may have come in since.
    if let Some(outcome) = repeated_request(connection, upload).await? {
        return Ok(outcome);
    }
    // Before the key changes hands, so that a refused upload leaves the other one as it is.
    if !fits_limits(connection, upload, limits).await? {
        return Ok(CreateOutcome::TooManyWaiting);
    }
    sqlx::query(
        "UPDATE uploads SET holds_key = 0, due_at = NULL, lease_token = NULL \
         WHERE bucket = $1 AND object_key = $2 AND holds_key = 1 AND (status = 'expired' \
         OR (status = 'rejected' AND deletes_file = 0 AND lease_token IS NULL))",
    )
    .bind(&upload.bucket)
    .bind(&upload.key)
    .execute(&mut *connection)
    .await?;
    let created = insert_upload(connection, upload).await?;
    Ok(created.map_or(CreateOutcome::KeyTaken, |created| {
        CreateOutcome::Created(Box::new(created))
    }))
}

async fn fits_limits(
    connection: &mut SqliteConnection,
    upload: &NewUpload,
    limits: WaitingLimits,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(uploads) FILTER (WHERE owner = ''), 0) < $3 \
         AND COALESCE(SUM(uploads) FILTER (WHERE owner = $2), 0) < $4 \
         FROM waiting_uploads WHERE api_key_id = $1 AND owner IN ('', $2)",
    )
    .bind(&upload.api_key_id)
    .bind(&upload.owner)
    .bind(limits.per_api_key)
    .bind(limits.per_owner)
    .fetch_one(connection)
    .await
}

/// Returns `None` when another upload holds the bucket key.
async fn insert_upload(
    connection: &mut SqliteConnection,
    upload: &NewUpload,
) -> sqlx::Result<Option<Upload>> {
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO uploads (id, api_key_id, idempotency_key, request_hash, bucket, \
         object_key, content_type, size, checksum_sha256, owner, external_id, recipe, metadata, \
         multipart, traceparent, created_at, expires_at, checks_end_at, due_at, status, holds_key, \
         check_requested, deletes_file) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, \
         $19, 'pending', 1, 0, 0) \
         ON CONFLICT DO NOTHING RETURNING {COLUMNS}"
    )))
    .bind(&upload.id)
    .bind(&upload.api_key_id)
    .bind(&upload.idempotency_key)
    .bind(&upload.request_hash)
    .bind(&upload.bucket)
    .bind(&upload.key)
    .bind(&upload.content_type)
    .bind(upload.size as i64)
    .bind(&upload.checksum_sha256)
    .bind(&upload.owner)
    .bind(&upload.external_id)
    .bind(&upload.recipe)
    .bind(Json(&upload.metadata))
    .bind(upload.multipart.as_ref().map(Json))
    .bind(&upload.traceparent)
    .bind(upload.created_at.as_millisecond())
    .bind(upload.expires_at.as_millisecond())
    .bind(upload.checks_end_at.as_millisecond())
    .bind(upload.first_check_at.as_millisecond())
    .fetch_optional(connection)
    .await?
    .as_ref()
    .map(upload_from_row)
    .transpose()
}

/// The outcome when the idempotency key was used before.
async fn repeated_request(
    connection: &mut SqliteConnection,
    upload: &NewUpload,
) -> sqlx::Result<Option<CreateOutcome>> {
    let lookup = find_repeated_request(
        connection,
        &upload.api_key_id,
        &upload.idempotency_key,
        &upload.request_hash,
    )
    .await?;
    Ok(match lookup {
        IdempotencyLookup::Repeated(upload) => Some(CreateOutcome::Repeated(upload)),
        IdempotencyLookup::Conflict => Some(CreateOutcome::IdempotencyConflict),
        IdempotencyLookup::Unused => None,
    })
}

async fn find_repeated_request(
    connection: &mut SqliteConnection,
    api_key_id: &str,
    idempotency_key: &str,
    request_hash: &str,
) -> sqlx::Result<IdempotencyLookup> {
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS}, request_hash FROM uploads \
         WHERE api_key_id = $1 AND idempotency_key = $2"
    )))
    .bind(api_key_id)
    .bind(idempotency_key)
    .fetch_optional(connection)
    .await?;
    let Some(row) = row else {
        return Ok(IdempotencyLookup::Unused);
    };
    if row.try_get::<String, _>("request_hash")? != request_hash {
        return Ok(IdempotencyLookup::Conflict);
    }
    Ok(IdempotencyLookup::Repeated(Box::new(upload_from_row(
        &row,
    )?)))
}

async fn find_upload(
    connection: &mut SqliteConnection,
    api_key_id: &str,
    id: &str,
) -> sqlx::Result<Option<Upload>> {
    sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM uploads WHERE id = $1 AND api_key_id = $2"
    )))
    .bind(id)
    .bind(api_key_id)
    .fetch_optional(connection)
    .await?
    .as_ref()
    .map(upload_from_row)
    .transpose()
}

pub async fn upload_of_job(
    connection: &mut SqliteConnection,
    upload_id: &str,
) -> sqlx::Result<Upload> {
    let query = AssertSqlSafe(format!("SELECT {COLUMNS} FROM uploads WHERE id = $1"));
    let row = sqlx::query(query).bind(upload_id).fetch_one(connection);
    upload_from_row(&row.await?)
}

fn upload_from_row(row: &SqliteRow) -> sqlx::Result<Upload> {
    Ok(Upload {
        id: row.try_get("id")?,
        bucket: row.try_get("bucket")?,
        key: row.try_get("object_key")?,
        content_type: row.try_get("content_type")?,
        size: row.try_get("size")?,
        checksum_sha256: row.try_get("checksum_sha256")?,
        owner: row.try_get("owner")?,
        external_id: row.try_get("external_id")?,
        recipe: row.try_get("recipe")?,
        metadata: row.try_get::<Json<_>, _>("metadata")?.0,
        multipart: row
            .try_get::<Option<Json<_>>, _>("multipart")?
            .map(|json| json.0),
        traceparent: row.try_get("traceparent")?,
        status: decode(row, "status")?,
        created_at: timestamp(row, "created_at")?,
        expires_at: timestamp(row, "expires_at")?,
        checks_end_at: timestamp(row, "checks_end_at")?,
        tries: row.try_get("tries")?,
        file: row
            .try_get::<Option<Json<_>>, _>("file")?
            .map(|json| json.0),
        rejection: row
            .try_get::<Option<Json<_>>, _>("rejection")?
            .map(|json| json.0),
        finished_at: optional_timestamp(row, "finished_at")?,
    })
}

fn to_json(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).expect("records serialize to JSON")
}
