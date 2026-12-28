use sqlx::{AnyConnection, AssertSqlSafe, Row};

use super::{
    Store, StoreError,
    jobs::{insert_jobs, jobs_of},
    placeholders,
    uploads::find_upload,
    wake::classes,
};
use crate::model::{JobStatus, NewJob, UploadStatus};

/// A request to run a recipe on a completed upload.
#[derive(Clone, Debug)]
pub struct NewProcessRequest {
    pub api_key_id: String,
    pub idempotency_key: String,
    /// Identifies the upload and the recipe, to tell a repeated request from a different one.
    pub request_hash: String,
    pub upload_id: String,
    pub recipe: String,
    pub jobs: Vec<NewJob>,
}

#[derive(Debug, PartialEq)]
pub enum ProcessOutcome {
    Started,
    /// The request was made before.
    Repeated,
    /// The idempotency key belongs to a different request.
    IdempotencyConflict,
    NotFound,
    NotCompleted,
    UploadDeleted,
    /// A job that the request would replace has not ended.
    JobPending,
}

impl Store {
    /// The outcome when the idempotency key was used before to process an upload.
    pub async fn find_repeated_process_request(
        &self,
        api_key_id: &str,
        idempotency_key: &str,
        request_hash: &str,
    ) -> Result<Option<ProcessOutcome>, StoreError> {
        self.read(async |connection| {
            find_repeated(connection, api_key_id, idempotency_key, request_hash).await
        })
        .await
    }

    /// Creates jobs for a completed upload. Each replaces the job of the upload with the same name,
    /// with its result.
    pub async fn process_upload(
        &self,
        request: NewProcessRequest,
    ) -> Result<ProcessOutcome, StoreError> {
        let job_classes = classes(&request.jobs);
        let (outcome, bucket) = self
            .writer
            .run(request, |request, connection| {
                Box::pin(process_upload(connection, request))
            })
            .await?;
        if let Some(bucket) = bucket {
            self.wake_jobs(&bucket, job_classes);
        }
        Ok(outcome)
    }
}

/// Also returns the bucket of the upload if its new jobs were created.
async fn process_upload(
    connection: &mut AnyConnection,
    request: &NewProcessRequest,
) -> sqlx::Result<(ProcessOutcome, Option<String>)> {
    let refused = |outcome| Ok((outcome, None));
    // The caller looked this up before, but the same request may have come in since.
    let repeated = find_repeated(
        connection,
        &request.api_key_id,
        &request.idempotency_key,
        &request.request_hash,
    );
    if let Some(outcome) = repeated.await? {
        return refused(outcome);
    }
    let upload = find_upload(connection, &request.api_key_id, &request.upload_id).await?;
    let Some(upload) = upload else {
        return refused(ProcessOutcome::NotFound);
    };
    if upload.status != UploadStatus::Completed {
        return refused(ProcessOutcome::NotCompleted);
    }
    if upload.deleted_at.is_some() {
        return refused(ProcessOutcome::UploadDeleted);
    }

    // Two runs would write to one folder, and a mix of their outputs could stay there.
    let jobs = jobs_of(connection, &upload.id).await?;
    let is_replaced = |name: &str| request.jobs.iter().any(|job| job.name == name);
    if jobs
        .iter()
        .any(|job| job.status == JobStatus::Pending && is_replaced(&job.name))
    {
        return refused(ProcessOutcome::JobPending);
    }
    // The new jobs have IDs of their own, so nothing that knows an old one can change them.
    let query = format!(
        "DELETE FROM jobs WHERE upload_id = $1 AND name IN ({})",
        placeholders(2, request.jobs.len())
    );
    let mut query = sqlx::query(AssertSqlSafe(query)).bind(&upload.id);
    for job in &request.jobs {
        query = query.bind(&job.name);
    }
    query.execute(&mut *connection).await?;
    insert_jobs(connection, &upload.id, &request.jobs).await?;
    sqlx::query("UPDATE uploads SET recipe = $1 WHERE id = $2")
        .bind(&request.recipe)
        .bind(&upload.id)
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "INSERT INTO process_requests (api_key_id, idempotency_key, request_hash, upload_id) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(&request.api_key_id)
    .bind(&request.idempotency_key)
    .bind(&request.request_hash)
    .bind(&upload.id)
    .execute(connection)
    .await?;
    Ok((ProcessOutcome::Started, Some(upload.bucket)))
}

async fn find_repeated(
    connection: &mut AnyConnection,
    api_key_id: &str,
    idempotency_key: &str,
    request_hash: &str,
) -> sqlx::Result<Option<ProcessOutcome>> {
    let row = sqlx::query(
        "SELECT request_hash FROM process_requests \
         WHERE api_key_id = $1 AND idempotency_key = $2",
    )
    .bind(api_key_id)
    .bind(idempotency_key)
    .fetch_optional(connection)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(
        if row.try_get::<String, _>("request_hash")? == request_hash {
            ProcessOutcome::Repeated
        } else {
            ProcessOutcome::IdempotencyConflict
        },
    ))
}
