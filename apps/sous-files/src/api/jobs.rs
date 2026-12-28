use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};

use super::{
    Api,
    error::ApiError,
    id::Id,
    lists::{cursor, page_request},
    uploads::check_name,
};
use crate::{
    config::ApiKey,
    model::{Job, JobStatus, Listed},
    store::{JobFilter, RetryOutcome},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    status: Option<JobStatus>,
    bucket: Option<String>,
    upload_id: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Serialize)]
pub struct JobList {
    jobs: Vec<Listed<Job>>,
    next_cursor: Option<String>,
}

pub async fn list(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    request: Result<Query<ListRequest>, QueryRejection>,
) -> Result<Json<JobList>, ApiError> {
    let Query(request) = request?;
    let page = page_request("job", request.limit, request.cursor.as_deref())?;
    check_name("bucket", request.bucket.as_deref())?;
    check_name("upload_id", request.upload_id.as_deref())?;
    let filter = JobFilter {
        status: request.status,
        bucket: request.bucket,
        upload_id: request.upload_id,
    };
    let _slot = api.admission.take_list_slot(&api_key)?;
    let page = api.store.list_jobs(&api_key.id, filter, page).await?;
    Ok(Json(JobList {
        jobs: page.items,
        next_cursor: page.next.as_deref().map(cursor),
    }))
}

pub async fn retry(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    Id(id): Id,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    match api.store.retry_job(&api_key.id, &id).await? {
        RetryOutcome::Retried(job) => Ok((StatusCode::ACCEPTED, Json(*job))),
        RetryOutcome::NotFailed => Err(ApiError::conflict(
            "job_not_failed",
            "only a failed job can be retried",
        )),
        RetryOutcome::UploadDeleted => Err(ApiError::upload_deleted()),
        RetryOutcome::NotFound => Err(ApiError::not_found("no such job")),
    }
}
