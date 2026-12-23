use std::time::Duration;

use jiff::Timestamp;
use sqlx::{AssertSqlSafe, Row, SqliteConnection, sqlite::SqliteRow, types::Json};
use uuid::Uuid;

use super::{
    Lease, Leased, Queue, Store, StoreError,
    events::insert_events,
    row::{decode, optional_timestamp},
    uploads::upload_of_job,
};
use crate::{
    model::{
        Job, JobClass, JobError, JobStatus, MAX_ATTEMPTS, Media, NewEvent, NewJob, Output, Upload,
    },
    recipes::JobSpec,
};

const COLUMNS: &str =
    "id, name, spec ->> 'kind' AS kind, status, attempts, outputs, error, finished_at";

pub const TAKE_JOBS: &str = "UPDATE jobs \
    SET lease_token = $1, due_at = $2, attempts = attempts + 1 \
    WHERE id IN (SELECT id FROM jobs WHERE bucket = $3 AND class = $4 AND due_at <= $5 \
        ORDER BY due_at LIMIT $6) \
    RETURNING id, upload_id, name, spec, spec ->> 'kind' AS kind, attempts, blocked_since";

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
    NotFound,
}

/// Builds the events of a job that ended from the upload and all its jobs as they are then.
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
                        .bind(limit)
                        .fetch_all(&mut *connection)
                        .await?;
                    let mut taken = Vec::with_capacity(rows.len());
                    for row in &rows {
                        let upload = upload_of_job(connection, row.try_get("upload_id")?).await?;
                        let item = work_from_row(row, upload)?;
                        let lease = Lease {
                            queue: Queue::Jobs,
                            id: item.id.clone(),
                            token: token.clone(),
                        };
                        taken.push(Leased { lease, item });
                    }
                    Ok(taken)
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
        let is_finished = self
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
        self.deliveries_wanted.notify_waiters();
        Ok(is_finished)
    }

    /// Plans another attempt. With `counts_attempt` unset, this one is given back, and the job
    /// counts as blocked from now on.
    pub async fn postpone_job(
        &self,
        lease: &Lease,
        next_attempt_at: Timestamp,
        counts_attempt: bool,
    ) -> Result<bool, StoreError> {
        let changes = if counts_attempt {
            ", lease_token = NULL, blocked_since = NULL"
        } else {
            ", lease_token = NULL, attempts = attempts - 1, blocked_since = \
             coalesce(blocked_since, CAST(unixepoch('subsec') * 1000 AS INTEGER))"
        };
        self.set_due(lease, next_attempt_at, changes).await
    }

    /// Starts a failed job of this API key again.
    pub async fn retry_job(
        &self,
        api_key_id: &str,
        job_id: &str,
    ) -> Result<RetryOutcome, StoreError> {
        let ids = (api_key_id.to_owned(), job_id.to_owned());
        let outcome = self
            .writer
            .run(ids, |(api_key_id, job_id), connection| {
                Box::pin(retry_job(connection, api_key_id, job_id))
            })
            .await?;
        self.jobs_wanted.notify_waiters();
        Ok(outcome)
    }
}

async fn finish_job(
    connection: &mut SqliteConnection,
    lease: &Lease,
    result: &Result<Vec<Output>, JobError>,
    media: Option<&Media>,
    events: JobEvents,
) -> sqlx::Result<bool> {
    let status = match result {
        Ok(_) => JobStatus::Completed,
        Err(_) => JobStatus::Failed,
    };
    // A job that was only taken to end it has one attempt too many.
    let upload_id: Option<String> = sqlx::query_scalar(
        "UPDATE jobs SET status = $1, outputs = $2, error = $3, finished_at = $4, \
         due_at = NULL, lease_token = NULL, attempts = min(attempts, $5) \
         WHERE id = $6 AND lease_token = $7 RETURNING upload_id",
    )
    .bind(status.as_str())
    .bind(result.as_ref().ok().map(Json))
    .bind(result.as_ref().err().map(Json))
    .bind(Timestamp::now().as_millisecond())
    .bind(MAX_ATTEMPTS)
    .bind(&lease.id)
    .bind(&lease.token)
    .fetch_optional(&mut *connection)
    .await?;
    let Some(upload_id) = upload_id else {
        return Ok(false);
    };
    if let Some(media) = media {
        // Leaves alone what a newer version may have added to the file.
        sqlx::query("UPDATE uploads SET file = json_set(file, '$.media', json($1)) WHERE id = $2")
            .bind(Json(media))
            .bind(&upload_id)
            .execute(&mut *connection)
            .await?;
    }
    let upload = upload_of_job(connection, &upload_id).await?;
    let jobs = jobs_of(connection, &upload_id).await?;
    let ended = jobs.iter().find(|job| job.id == lease.id);
    let ended = ended.ok_or(sqlx::Error::RowNotFound)?;
    insert_events(connection, &upload_id, &events(&upload, &jobs, ended)).await?;
    Ok(true)
}

async fn retry_job(
    connection: &mut SqliteConnection,
    api_key_id: &str,
    job_id: &str,
) -> sqlx::Result<RetryOutcome> {
    let retried = sqlx::query(AssertSqlSafe(format!(
        "UPDATE jobs SET status = 'pending', attempts = 0, error = NULL, finished_at = NULL, \
         blocked_since = NULL, due_at = $1 \
         WHERE id = $2 AND status = 'failed' AND EXISTS (SELECT 1 FROM uploads \
             WHERE id = jobs.upload_id AND api_key_id = $3) RETURNING {COLUMNS}"
    )))
    .bind(Timestamp::now().as_millisecond())
    .bind(job_id)
    .bind(api_key_id)
    .fetch_optional(&mut *connection)
    .await?;
    if let Some(row) = retried {
        return Ok(RetryOutcome::Retried(Box::new(job_from_row(&row)?)));
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs JOIN uploads ON uploads.id = jobs.upload_id \
         WHERE jobs.id = $1 AND uploads.api_key_id = $2)",
    )
    .bind(job_id)
    .bind(api_key_id)
    .fetch_one(connection)
    .await?;
    Ok(if exists {
        RetryOutcome::NotFailed
    } else {
        RetryOutcome::NotFound
    })
}

pub async fn insert_jobs(
    connection: &mut SqliteConnection,
    upload_id: &str,
    jobs: &[NewJob],
) -> sqlx::Result<()> {
    let now = Timestamp::now().as_millisecond();
    for job in jobs {
        sqlx::query(
            "INSERT INTO jobs (id, upload_id, bucket, name, spec, class, status, attempts, \
             due_at) SELECT $1, id, bucket, $2, $3, $4, 'pending', 0, $5 FROM uploads WHERE id = $6",
        )
        .bind(&job.id)
        .bind(&job.name)
        .bind(Json(&job.spec))
        .bind(job.class.as_str())
        .bind(now)
        .bind(upload_id)
        .execute(&mut *connection)
        .await?;
    }
    Ok(())
}

/// In the order of the recipe, in which they were created.
pub async fn jobs_of(connection: &mut SqliteConnection, upload_id: &str) -> sqlx::Result<Vec<Job>> {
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

fn job_from_row(row: &SqliteRow) -> sqlx::Result<Job> {
    Ok(Job {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        kind: row.try_get("kind")?,
        status: decode(row, "status")?,
        attempts: row.try_get("attempts")?,
        outputs: row
            .try_get::<Option<Json<_>>, _>("outputs")?
            .map(|json| json.0)
            .unwrap_or_default(),
        error: row
            .try_get::<Option<Json<_>>, _>("error")?
            .map(|json| json.0),
        finished_at: optional_timestamp(row, "finished_at")?,
    })
}

fn work_from_row(row: &SqliteRow, upload: Upload) -> sqlx::Result<JobWork> {
    Ok(JobWork {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        kind: row.try_get("kind")?,
        spec: serde_json::from_str(row.try_get("spec")?).ok(),
        attempts: row.try_get("attempts")?,
        blocked_since: optional_timestamp(row, "blocked_since")?,
        upload,
    })
}
