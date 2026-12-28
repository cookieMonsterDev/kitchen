use std::{collections::BTreeSet, time::Duration};

use jiff::Timestamp;
use serde::Deserialize;
use sqlx::{AnyConnection, AssertSqlSafe, Row, any::AnyRow};
use uuid::Uuid;

use super::{
    Lease, Leased, Queue, Store, StoreError, Worker,
    events::insert_events,
    row::{decode, json, number, optional_json, optional_timestamp, to_json},
    uploads::{record_media, upload_of_job, uploads_by_id},
    value_rows,
};
use crate::{
    model::{
        Job, JobClass, JobError, JobStatus, MAX_ATTEMPTS, Media, NewEvent, NewJob, Output, Upload,
    },
    recipes::JobSpec,
};

pub(super) const COLUMNS: &str =
    "id, upload_id, name, spec, status, attempts, outputs, error, finished_at";

pub const TAKE_JOBS: &str = "UPDATE jobs \
    SET lease_token = $1, due_at = $2, attempts = attempts + 1 \
    WHERE id IN (SELECT id FROM jobs WHERE bucket = $3 AND class = $4 AND due_at <= $5 \
        ORDER BY due_at LIMIT $6) \
    RETURNING id, upload_id, name, spec, attempts, blocked_since";

/// A taken job with what it needs to run.
#[derive(Clone, Debug)]
pub struct JobWork {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// `None` when a newer version recorded a spec that this one cannot read.
    pub spec: Option<JobSpec>,
    /// Attempts started so far, including this one.
    pub attempts: u32,
    /// Since when the bucket or the node has kept the job from running.
    pub blocked_since: Option<Timestamp>,
    /// It is completed, so it has a file.
    pub upload: Upload,
}

#[derive(Debug)]
pub enum RetryOutcome {
    Retried(Box<Job>),
    /// Only failed jobs can be retried.
    NotFailed,
    UploadDeleted,
    NotFound,
}

/// Builds the events of a job that ended from the upload and all its jobs as they are then. There is
/// at least one.
pub type JobEvents = fn(upload: &Upload, jobs: &[Job], ended: &Job) -> Vec<NewEvent>;

impl Store {
    /// Leases due jobs of a bucket, the longest waiting first, and counts an attempt for each.
    pub async fn take_jobs(
        &self,
        bucket: &str,
        class: JobClass,
        limit: u32,
        lease_duration: Duration,
    ) -> Result<Vec<Leased<JobWork>>, StoreError> {
        self.writer
            .run(bucket.to_owned(), move |bucket, connection| {
                Box::pin(async move {
                    let now = Timestamp::now();
                    let token = Uuid::now_v7().simple().to_string();
                    let rows = sqlx::query(TAKE_JOBS)
                        .bind(&token)
                        .bind((now + lease_duration).as_millisecond())
                        .bind(bucket)
                        .bind(class.as_str())
                        .bind(now.as_millisecond())
                        .bind(i64::from(limit))
                        .fetch_all(&mut *connection)
                        .await?;
                    let upload_ids: BTreeSet<&str> = rows
                        .iter()
                        .map(|row| row.try_get("upload_id"))
                        .collect::<sqlx::Result<_>>()?;
                    let uploads = uploads_by_id(connection, &upload_ids).await?;
                    rows.iter()
                        .map(|row| {
                            let upload = uploads.get(row.try_get::<&str, _>("upload_id")?);
                            let upload = upload.ok_or(sqlx::Error::RowNotFound)?;
                            let item = work_from_row(row, upload.clone())?;
                            let lease = Lease {
                                queue: Queue::Jobs,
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

    /// Ends a job for good, together with its events. `media` is what the job learned about
    /// the file. Returns `false`, having changed nothing, when the lease was lost.
    pub async fn finish_job(
        &self,
        lease: &Lease,
        result: Result<Vec<Output>, JobError>,
        media: Option<Media>,
        events: JobEvents,
    ) -> Result<bool, StoreError> {
        let input = (lease.clone(), result, media);
        let finished = self
            .writer
            .run(input, move |(lease, result, media), connection| {
                Box::pin(finish_job(
                    connection,
                    lease,
                    result,
                    media.as_ref(),
                    events,
                ))
            })
            .await?;
        if let Some(api_key_id) = &finished {
            self.wake_deliveries(api_key_id);
        }
        Ok(finished.is_some())
    }

    /// Plans another attempt. With `counts_attempt` unset, this one is given back, and the job
    /// counts as blocked from now on.
    pub async fn postpone_job(
        &self,
        lease: &Lease,
        next_attempt_at: Timestamp,
        counts_attempt: bool,
    ) -> Result<bool, StoreError> {
        self.writer
            .run(lease.clone(), move |lease, connection| {
                Box::pin(async move {
                    let updated = sqlx::query(
                        "UPDATE jobs SET due_at = $1, lease_token = NULL, \
                         attempts = attempts - $2, \
                         blocked_since = CASE WHEN $2 = 1 THEN COALESCE(blocked_since, $3) END \
                         WHERE id = $4 AND lease_token = $5",
                    )
                    .bind(next_attempt_at.as_millisecond())
                    .bind(i64::from(!counts_attempt))
                    .bind(Timestamp::now().as_millisecond())
                    .bind(&lease.id)
                    .bind(&lease.token)
                    .execute(connection)
                    .await?;
                    Ok(updated.rows_affected() == 1)
                })
            })
            .await
    }

    /// Starts a failed job of this API key again.
    pub async fn retry_job(
        &self,
        api_key_id: &str,
        job_id: &str,
    ) -> Result<RetryOutcome, StoreError> {
        let ids = (api_key_id.to_owned(), job_id.to_owned());
        let (outcome, wanted) = self
            .writer
            .run(ids, |(api_key_id, job_id), connection| {
                Box::pin(retry_job(connection, api_key_id, job_id))
            })
            .await?;
        if let Some(worker) = wanted {
            self.wake(&worker);
        }
        Ok(outcome)
    }
}

/// Returns the API key of the events, or `None` when the lease was lost.
async fn finish_job(
    connection: &mut AnyConnection,
    lease: &Lease,
    result: &Result<Vec<Output>, JobError>,
    media: Option<&Media>,
    events: JobEvents,
) -> sqlx::Result<Option<String>> {
    let status = match result {
        Ok(_) => JobStatus::Completed,
        Err(_) => JobStatus::Failed,
    };
    // A job that was only taken to end it has one attempt too many.
    let upload_id: Option<String> = sqlx::query_scalar(
        "UPDATE jobs SET status = $1, outputs = $2, error = $3, finished_at = $4, \
         due_at = NULL, lease_token = NULL, attempts = CASE WHEN attempts > $5 THEN $5 ELSE attempts END \
         WHERE id = $6 AND lease_token = $7 RETURNING upload_id",
    )
    .bind(status.as_str())
    .bind(result.as_ref().ok().map(to_json))
    .bind(result.as_ref().err().map(to_json))
    .bind(Timestamp::now().as_millisecond())
    .bind(i64::from(MAX_ATTEMPTS))
    .bind(&lease.id)
    .bind(&lease.token)
    .fetch_optional(&mut *connection)
    .await?;
    let Some(upload_id) = upload_id else {
        return Ok(None);
    };
    let upload = match media {
        Some(media) => record_media(connection, &upload_id, media).await?,
        None => upload_of_job(connection, &upload_id).await?,
    };
    let jobs = jobs_of(connection, &upload_id).await?;
    let ended = jobs.iter().find(|job| job.id == lease.id);
    let ended = ended.ok_or(sqlx::Error::RowNotFound)?;
    let events = events(&upload, &jobs, ended);
    insert_events(connection, &upload_id, &events).await
}

/// Also returns the worker for the job, if it is due again.
async fn retry_job(
    connection: &mut AnyConnection,
    api_key_id: &str,
    job_id: &str,
) -> sqlx::Result<(RetryOutcome, Option<Worker>)> {
    let retried = sqlx::query(AssertSqlSafe(format!(
        "UPDATE jobs SET status = 'pending', attempts = 0, error = NULL, finished_at = NULL, \
         blocked_since = NULL, due_at = $1 \
         WHERE id = $2 AND status = 'failed' AND EXISTS (SELECT 1 FROM uploads \
             WHERE id = jobs.upload_id AND api_key_id = $3 AND deleted_at IS NULL) \
         RETURNING {COLUMNS}, bucket, class"
    )))
    .bind(Timestamp::now().as_millisecond())
    .bind(job_id)
    .bind(api_key_id)
    .fetch_optional(&mut *connection)
    .await?;
    if let Some(row) = retried {
        let worker = Worker::Jobs {
            bucket: row.try_get("bucket")?,
            class: decode(&row, "class")?,
        };
        let job = Box::new(job_from_row(&row)?);
        return Ok((RetryOutcome::Retried(job), Some(worker)));
    }
    let deleted_at: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT uploads.deleted_at FROM jobs JOIN uploads ON uploads.id = jobs.upload_id \
         WHERE jobs.id = $1 AND uploads.api_key_id = $2",
    )
    .bind(job_id)
    .bind(api_key_id)
    .fetch_optional(connection)
    .await?;
    let outcome = match deleted_at {
        Some(None) => RetryOutcome::NotFailed,
        Some(Some(_)) => RetryOutcome::UploadDeleted,
        None => RetryOutcome::NotFound,
    };
    Ok((outcome, None))
}

pub async fn insert_jobs(
    connection: &mut AnyConnection,
    upload_id: &str,
    jobs: &[NewJob],
) -> sqlx::Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    let query = format!(
        "INSERT INTO jobs (id, upload_id, api_key_id, bucket, name, spec, class, status, attempts, \
             due_at) \
         SELECT job.column1, uploads.id, uploads.api_key_id, uploads.bucket, job.column2, \
             job.column3, job.column4, 'pending', 0, $1 \
         FROM uploads, (VALUES {}) AS job WHERE uploads.id = $2",
        value_rows(3, jobs.len(), 4)
    );
    let mut query = sqlx::query(AssertSqlSafe(query))
        .bind(Timestamp::now().as_millisecond())
        .bind(upload_id);
    for job in jobs {
        query = query
            .bind(&job.id)
            .bind(&job.name)
            .bind(to_json(&job.spec))
            .bind(job.class.as_str());
    }
    query.execute(connection).await?;
    Ok(())
}

/// In the order of the recipe, in which they were created.
pub async fn jobs_of(connection: &mut AnyConnection, upload_id: &str) -> sqlx::Result<Vec<Job>> {
    sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM jobs WHERE upload_id = $1 ORDER BY id"
    )))
    .bind(upload_id)
    .fetch_all(connection)
    .await?
    .iter()
    .map(job_from_row)
    .collect()
}

pub(super) fn job_from_row(row: &AnyRow) -> sqlx::Result<Job> {
    Ok(Job {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        kind: kind(row)?,
        status: decode(row, "status")?,
        attempts: number(row, "attempts")?,
        outputs: optional_json(row, "outputs")?.unwrap_or_default(),
        error: optional_json(row, "error")?,
        finished_at: optional_timestamp(row, "finished_at")?,
    })
}

fn work_from_row(row: &AnyRow, upload: Upload) -> sqlx::Result<JobWork> {
    Ok(JobWork {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        kind: kind(row)?,
        spec: serde_json::from_str(row.try_get("spec")?).ok(),
        attempts: number(row, "attempts")?,
        blocked_since: optional_timestamp(row, "blocked_since")?,
        upload,
    })
}

/// Every version has the kind in the spec, also one whose specs this version cannot read.
fn kind(row: &AnyRow) -> sqlx::Result<String> {
    #[derive(Deserialize)]
    struct Spec {
        kind: String,
    }
    json(row, "spec").map(|spec: Spec| spec.kind)
}
