use std::sync::Arc;

use axum::{Extension, Json, extract::State, http::StatusCode};

use super::{Api, error::ApiError, id::Id};
use crate::{config::ApiKey, model::Job, store::RetryOutcome};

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
        RetryOutcome::UploadDeleted => Err(ApiError::conflict(
            "upload_deleted",
            "the files of this upload were deleted",
        )),
        RetryOutcome::NotFound => Err(ApiError::not_found("no such job")),
    }
}
