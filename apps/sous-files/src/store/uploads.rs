use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

use jiff::Timestamp;
use serde_json::Value;
use sqlx::{
    Any, AnyConnection, AssertSqlSafe, Connection, Row,
    any::{AnyArguments, AnyRow},
    query::Query,
};
use uuid::Uuid;

use super::{
    Lease, Leased, Queue, Store, StoreError, Worker,
    events::{events_of, insert_events},
    jobs::{insert_jobs, jobs_of},
    placeholders,
    row::{decode, json, number, optional_json, optional_timestamp, timestamp, to_json},
    wake::classes,
};
use crate::model::{
    Event, File, Job, Media, NewEvent, NewJob, NewUpload, Rejection, Upload, UploadStatus,
};

pub(super) const COLUMNS: &str = "id, bucket, key, content_type, size, \
    checksum_sha256, owner, external_id, recipe, metadata, multipart, traceparent, status, \
    created_at, expires_at, checks_end_at, tries, file, rejection, finished_at, deleted_at";

/// What every new upload has.
pub(super) const NEW_COLUMNS: &str = "id, api_key_id, idempotency_key, request_hash, bucket, \
    key, content_type, size, checksum_sha256, owner, external_id, recipe, metadata, multipart, \
    traceparent, created_at, expires_at, checks_end_at";

/// Asks for a check now, at `$1`. The lease of a running check stays; it ends with another
/// check.
pub(super) const REQUEST_CHECK: &str = "UPDATE uploads SET check_requested = 1, \
    due_at = CASE WHEN lease_token IS NULL THEN $1 ELSE due_at END \
    WHERE holds_key = 1 AND status IN ('pending', 'expired')";

/// The checks of bucket `$1` that are due at `$2`: up to `$3`, signalled ones first, and of the
/// others at most `$4`.
pub(super) const DUE_CHECKS: &str = "SELECT id FROM ( \
        SELECT * FROM (SELECT id, check_requested, due_at FROM uploads \
            WHERE bucket = $1 AND check_requested = 1 AND due_at <= $2 \
            ORDER BY due_at LIMIT $3) AS signalled \
        UNION ALL SELECT * FROM (SELECT id, check_requested, due_at FROM uploads \
            WHERE bucket = $1 AND check_requested = 0 AND due_at <= $2 \
            ORDER BY due_at LIMIT $4) AS scheduled) AS due \
    ORDER BY check_requested DESC, due_at LIMIT $3";

/// Whether the upload that holds a key gives it up to a new one: it expired, or its file was rejected
/// and nothing is left to do about it.
pub(super) const GIVES_UP_KEY: &str = "(status = 'expired' \
    OR (status = 'rejected' AND deletes_file = 0 AND lease_token IS NULL))";

/// Whether an upload has no file in the bucket that is still its own after a rejection. The bucket
/// kept such a file until somebody deleted the upload.
pub(super) const OWNS_NO_REJECTED_FILE: &str =
    "(COALESCE(is_file_kept, 0) = 0 OR deleted_at IS NOT NULL)";

/// Most keys that one stored file can stand for, when its event does not say how it is encoded.
pub const MAX_KEYS_OF_FILE: usize = 4;

/// `$2` is the bucket, and the keys follow.
pub(super) fn of_keys(count: usize) -> String {
    format!("AND bucket = $2 AND key IN ({})", placeholders(3, count))
}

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
pub struct UploadDetails {
    pub upload: Upload,
    pub jobs: Vec<Job>,
    pub events: Vec<Event>,
}

/// Due checks that were taken, by what asked for them.
#[derive(Debug)]
pub struct TakenChecks {
    pub signalled: Vec<Leased<Upload>>,
    pub scheduled: Vec<Leased<Upload>>,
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
    /// The outcome when the idempotency key was used before.
    pub async fn find_repeated_request(
        &self,
        api_key_id: &str,
        idempotency_key: &str,
        request_hash: &str,
    ) -> Result<Option<CreateOutcome>, StoreError> {
        self.read(async |connection| {
            find_repeated_request(connection, api_key_id, idempotency_key, request_hash).await
        })
        .await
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
        self.read(async |connection| {
            let Some(upload) = find_upload(connection, api_key_id, id).await? else {
                return Ok(None);
            };
            // It has neither jobs nor events, and most reads are of waiting uploads.
            if upload.status == UploadStatus::Pending {
                return Ok(Some(UploadDetails {
                    upload,
                    jobs: Vec::new(),
                    events: Vec::new(),
                }));
            }
            // All reads see the same moment, so a completed job comes with its media details.
            let mut snapshot = connection.begin_with(self.engine.begin_read()).await?;
            let Some(upload) = find_upload(&mut snapshot, api_key_id, id).await? else {
                return Ok(None);
            };
            Ok(Some(UploadDetails {
                upload,
                jobs: jobs_of(&mut snapshot, id).await?,
                events: events_of(&mut snapshot, id).await?,
            }))
        })
        .await
    }

    /// Asks for a check now. An upload that needs none is returned unchanged.
    pub async fn request_check(
        &self,
        api_key_id: &str,
        id: &str,
    ) -> Result<Option<Upload>, StoreError> {
        let ids = (api_key_id.to_owned(), id.to_owned());
        let (upload, is_requested) = self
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
                    Ok(match updated {
                        Some(row) => (Some(upload_from_row(&row)?), true),
                        None => (find_upload(connection, api_key_id, id).await?, false),
                    })
                })
            })
            .await?;
        if let Some(upload) = upload.as_ref().filter(|_| is_requested) {
            let bucket = upload.bucket.clone();
            self.wake(&Worker::Checks { bucket });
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
            .run((bucket.to_owned(), keys), |(bucket, keys), connection| {
                Box::pin(async move {
                    let query = format!("{REQUEST_CHECK} {}", of_keys(keys.len()));
                    // Each number of keys is a statement of its own. The cache of the connection
                    // keeps those for one file, the usual case, but has no room for all others.
                    let mut query = sqlx::query(AssertSqlSafe(query))
                        .persistent(keys.len() <= MAX_KEYS_OF_FILE)
                        .bind(Timestamp::now().as_millisecond())
                        .bind(bucket);
                    for key in keys {
                        query = query.bind(key);
                    }
                    Ok(query.execute(connection).await?.rows_affected())
                })
            })
            .await?;
        if requested > 0 {
            let bucket = bucket.to_owned();
            self.wake(&Worker::Checks { bucket });
        }
        Ok(())
    }

    /// Counts the uploads of each bucket that still need a check, a job or a deletion.
    pub async fn unfinished_uploads(&self) -> Result<Vec<(String, i64)>, StoreError> {
        let query = "SELECT bucket, COUNT(*) FROM ( \
                SELECT bucket, id FROM uploads WHERE due_at IS NOT NULL \
                UNION SELECT bucket, upload_id FROM jobs WHERE due_at IS NOT NULL \
                UNION SELECT bucket, id FROM deletions) AS unfinished \
            GROUP BY bucket ORDER BY bucket";
        self.read(async |connection| sqlx::query_as(query).fetch_all(connection).await)
            .await
    }

    /// Leases up to `limit` due checks of a bucket and counts a try for each: signalled ones
    /// first, then at most `scheduled_limit` others. Of each kind, the longest waiting come first.
    /// This includes rejected uploads whose file is to be deleted.
    pub async fn take_checks(
        &self,
        bucket: &str,
        limit: u32,
        scheduled_limit: u32,
        lease_duration: Duration,
    ) -> Result<TakenChecks, StoreError> {
        self.writer
            .run(bucket.to_owned(), move |bucket, connection| {
                Box::pin(async move {
                    let now = Timestamp::now();
                    // The result shows only new values, so the token tells what asked for a check.
                    let new_token = || Uuid::now_v7().simple().to_string();
                    let (signal_token, schedule_token) = (new_token(), new_token());
                    let rows = sqlx::query(AssertSqlSafe(format!(
                        "UPDATE uploads SET \
                         lease_token = CASE check_requested WHEN 1 THEN $5 ELSE $6 END, \
                         due_at = $7, check_requested = 0, tries = tries + 1 \
                         WHERE id IN ({DUE_CHECKS}) RETURNING {COLUMNS}, lease_token"
                    )))
                    .bind(bucket)
                    .bind(now.as_millisecond())
                    .bind(i64::from(limit))
                    .bind(i64::from(scheduled_limit))
                    .bind(&signal_token)
                    .bind(&schedule_token)
                    .bind((now + lease_duration).as_millisecond())
                    .fetch_all(connection)
                    .await?;
                    let checks = rows.iter().map(|row| {
                        let item = upload_from_row(row)?;
                        let lease = Lease {
                            queue: Queue::Checks,
                            id: item.id.clone(),
                            token: row.try_get("lease_token")?,
                        };
                        Ok(Leased { lease, item })
                    });
                    let checks = checks.collect::<sqlx::Result<Vec<_>>>()?;
                    let (signalled, scheduled) = checks
                        .into_iter()
                        .partition(|check| check.lease.token == signal_token);
                    Ok(TakenChecks {
                        signalled,
                        scheduled,
                    })
                })
            })
            .await
    }

    /// Ends a check that has to be repeated. The next one runs at `next_check_at`, or at once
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

    /// Ends a check that failed, like [`Store::postpone_check`], but keeps the count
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
            let changes = "status = 'rejected', rejection = $5, is_file_kept = 1,";
            (changes, NextCheck::Only(None))
        };
        let end = CheckEnd {
            json: Some(to_json(rejection)),
            events: vec![event],
            ..CheckEnd::new(changes, next_check)
        };
        self.end_check(lease, end).await
    }

    /// Ends a check that deleted the file of a rejected upload. The next one deletes it again.
    pub async fn record_file_deleted(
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

    /// Ends a check of a rejected upload whose bucket now keeps such files. This one is still there
    /// only if it was never deleted, so before a second deletion it does not count as kept.
    pub async fn record_file_kept(&self, lease: &Lease) -> Result<bool, StoreError> {
        let changes = "is_file_kept = deletes_file, deletes_file = 0, tries = 0,";
        self.end_check(lease, CheckEnd::new(changes, NextCheck::Only(None)))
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
        let job_classes = classes(&jobs);
        let input = (lease.clone(), json, jobs, events);
        let ended = self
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
                         due_at = {due_at} WHERE id = $3 AND lease_token = $4 \
                         RETURNING bucket, check_requested"
                    ));
                    let mut query = sqlx::query_as::<_, (String, i64)>(query)
                        .bind(now)
                        .bind(next_check_at.map(Timestamp::as_millisecond))
                        .bind(&lease.id)
                        .bind(&lease.token);
                    if let Some(json) = json {
                        query = query.bind(json);
                    }
                    let ended = query.fetch_optional(&mut *connection).await?;
                    let Some((bucket, check_requested)) = ended else {
                        return Ok(None);
                    };
                    insert_jobs(connection, &lease.id, jobs).await?;
                    let api_key_id = insert_events(connection, &lease.id, events).await?;
                    Ok(Some((bucket, check_requested, api_key_id)))
                })
            })
            .await?;
        let Some((bucket, check_requested, api_key_id)) = ended else {
            return Ok(false);
        };
        self.wake_jobs(&bucket, job_classes);
        if let Some(api_key_id) = api_key_id {
            self.wake_deliveries(&api_key_id);
        }
        // It is due already then, for a deletion or because of a signal during the check.
        if check_requested == 1 {
            self.wake(&Worker::Checks { bucket });
        }
        Ok(true)
    }
}

async fn create_upload(
    connection: &mut AnyConnection,
    upload: &NewUpload,
    limits: WaitingLimits,
) -> sqlx::Result<CreateOutcome> {
    let created = || CreateOutcome::Created(Box::new(upload.clone().into()));
    // Nearly always this is all. Otherwise, the rest finds out why, and whether the key is free.
    if insert_upload(connection, upload, limits).await? {
        return Ok(created());
    }
    // The caller looked this up before, but the same request may have come in since.
    let repeated = find_repeated_request(
        connection,
        &upload.api_key_id,
        &upload.idempotency_key,
        &upload.request_hash,
    );
    if let Some(outcome) = repeated.await? {
        return Ok(outcome);
    }
    // Before the key changes hands, so that a refused upload leaves the other one as it is.
    if !fits_limits(connection, upload, limits).await? {
        return Ok(CreateOutcome::TooManyWaiting);
    }
    let released = release_key(connection, upload, GIVES_UP_KEY).await?;
    Ok(
        if released.is_some() && insert_upload(connection, upload, limits).await? {
            created()
        } else {
            CreateOutcome::KeyTaken
        },
    )
}

/// Takes the key of the new upload from the one that holds it, if `condition` is true for that one,
/// which deletes nothing at the key from then on. Returns the `checks_end_at` of that upload, or
/// `None` if the key stays with it.
pub(super) async fn release_key(
    connection: &mut AnyConnection,
    upload: &NewUpload,
    condition: &str,
) -> sqlx::Result<Option<Timestamp>> {
    let query = format!(
        "UPDATE uploads SET holds_key = 0, due_at = NULL, lease_token = NULL \
         WHERE bucket = $1 AND key = $2 AND holds_key = 1 AND {condition} \
         RETURNING checks_end_at"
    );
    sqlx::query(AssertSqlSafe(query))
        .bind(&upload.bucket)
        .bind(&upload.key)
        .fetch_optional(connection)
        .await?
        .map(|row| timestamp(&row, "checks_end_at"))
        .transpose()
}

async fn fits_limits(
    connection: &mut AnyConnection,
    upload: &NewUpload,
    limits: WaitingLimits,
) -> sqlx::Result<bool> {
    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT owner, uploads FROM waiting_uploads WHERE api_key_id = $1 AND owner IN ('', $2)",
    )
    .bind(&upload.api_key_id)
    .bind(&upload.owner)
    .fetch_all(connection)
    .await?;
    let is_below = |owner: &str, limit: u32| {
        let count = counts.iter().find(|(counted, _)| counted == owner);
        count.map_or(0, |(_, uploads)| *uploads) < i64::from(limit)
    };
    Ok(is_below("", limits.per_api_key) && is_below(&upload.owner, limits.per_owner))
}

/// Returns `false` when the request was made before, another upload holds the bucket key, or too many
/// are waiting.
async fn insert_upload(
    connection: &mut AnyConnection,
    upload: &NewUpload,
    limits: WaitingLimits,
) -> sqlx::Result<bool> {
    let query = format!(
        "INSERT INTO uploads ({NEW_COLUMNS}, due_at, status, holds_key, check_requested, \
         deletes_file) \
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, \
         $19, 'pending', 1, 0, 0 \
         WHERE COALESCE((SELECT uploads FROM waiting_uploads \
             WHERE api_key_id = $2 AND owner = ''), 0) < $20 \
         AND COALESCE((SELECT uploads FROM waiting_uploads \
             WHERE api_key_id = $2 AND owner = $10), 0) < $21 \
         ON CONFLICT DO NOTHING"
    );
    let inserted = bind_new_columns(sqlx::query(AssertSqlSafe(query)), upload)
        .bind(upload.first_check_at.as_millisecond())
        .bind(i64::from(limits.per_api_key))
        .bind(i64::from(limits.per_owner))
        .execute(connection)
        .await?;
    Ok(inserted.rows_affected() == 1)
}

/// Binds the values of [`NEW_COLUMNS`], which are `$1` to `$18`.
pub(super) fn bind_new_columns<'q>(
    query: Query<'q, Any, AnyArguments>,
    upload: &'q NewUpload,
) -> Query<'q, Any, AnyArguments> {
    query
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
        .bind(to_json(&upload.metadata))
        .bind(upload.multipart.as_ref().map(to_json))
        .bind(&upload.traceparent)
        .bind(upload.created_at.as_millisecond())
        .bind(upload.expires_at.as_millisecond())
        .bind(upload.checks_end_at.as_millisecond())
}

pub(super) async fn find_repeated_request(
    connection: &mut AnyConnection,
    api_key_id: &str,
    idempotency_key: &str,
    request_hash: &str,
) -> sqlx::Result<Option<CreateOutcome>> {
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS}, request_hash FROM uploads \
         WHERE api_key_id = $1 AND idempotency_key = $2"
    )))
    .bind(api_key_id)
    .bind(idempotency_key)
    .fetch_optional(connection)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.try_get::<String, _>("request_hash")? != request_hash {
        return Ok(Some(CreateOutcome::IdempotencyConflict));
    }
    let upload = upload_from_row(&row)?;
    Ok(Some(CreateOutcome::Repeated(Box::new(upload))))
}

pub(super) async fn find_upload(
    connection: &mut AnyConnection,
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
    connection: &mut AnyConnection,
    upload_id: &str,
) -> sqlx::Result<Upload> {
    let query = AssertSqlSafe(format!("SELECT {COLUMNS} FROM uploads WHERE id = $1"));
    let row = sqlx::query(query).bind(upload_id).fetch_one(connection);
    upload_from_row(&row.await?)
}

pub async fn uploads_by_id(
    connection: &mut AnyConnection,
    upload_ids: &BTreeSet<&str>,
) -> sqlx::Result<HashMap<String, Upload>> {
    if upload_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let query = format!(
        "SELECT {COLUMNS} FROM uploads WHERE id IN ({})",
        placeholders(1, upload_ids.len())
    );
    let mut query = sqlx::query(AssertSqlSafe(query));
    for id in upload_ids {
        query = query.bind(*id);
    }
    let rows = query.fetch_all(connection).await?;
    rows.iter()
        .map(|row| upload_from_row(row).map(|upload| (upload.id.clone(), upload)))
        .collect()
}

/// Leaves alone what a newer version may have added to the file.
pub async fn record_media(
    connection: &mut AnyConnection,
    upload_id: &str,
    media: &Media,
) -> sqlx::Result<Upload> {
    let row = sqlx::query("SELECT file FROM uploads WHERE id = $1")
        .bind(upload_id)
        .fetch_one(&mut *connection)
        .await?;
    let mut file: Value = json(&row, "file")?;
    file["media"] = serde_json::to_value(media).expect("records serialize to JSON");
    let row = sqlx::query(AssertSqlSafe(format!(
        "UPDATE uploads SET file = $1 WHERE id = $2 RETURNING {COLUMNS}"
    )))
    .bind(file.to_string())
    .bind(upload_id)
    .fetch_one(connection)
    .await?;
    upload_from_row(&row)
}

pub(super) fn upload_from_row(row: &AnyRow) -> sqlx::Result<Upload> {
    Ok(Upload {
        id: row.try_get("id")?,
        bucket: row.try_get("bucket")?,
        key: row.try_get("key")?,
        content_type: row.try_get("content_type")?,
        size: number(row, "size")?,
        checksum_sha256: row.try_get("checksum_sha256")?,
        owner: row.try_get("owner")?,
        external_id: row.try_get("external_id")?,
        recipe: row.try_get("recipe")?,
        metadata: json(row, "metadata")?,
        multipart: optional_json(row, "multipart")?,
        traceparent: row.try_get("traceparent")?,
        status: decode(row, "status")?,
        created_at: timestamp(row, "created_at")?,
        expires_at: timestamp(row, "expires_at")?,
        checks_end_at: timestamp(row, "checks_end_at")?,
        tries: number(row, "tries")?,
        file: optional_json(row, "file")?,
        rejection: optional_json(row, "rejection")?,
        finished_at: optional_timestamp(row, "finished_at")?,
        deleted_at: optional_timestamp(row, "deleted_at")?,
    })
}
