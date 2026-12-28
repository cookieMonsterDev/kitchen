//! Runs a recipe on the file of a completed upload.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};

use super::{
    UploadBody, describe, idempotency_conflict, no_such_upload, not_completed, permitted_bucket,
    request::{hash, idempotency_key, named_recipe, new_jobs},
};
use crate::{
    api::{Api, error::ApiError, id::Id},
    config::ApiKey,
    model::UploadStatus,
    store::{NewProcessRequest, ProcessOutcome, UploadDetails},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessRequest {
    recipe: String,
}

/// What a repeated request must have in common with the first one. The names and order of the
/// fields decide the stored hash, so keep them.
#[derive(Serialize)]
struct Identity<'a> {
    upload_id: &'a str,
    recipe: &'a str,
}

pub async fn process(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    Id(id): Id,
    headers: HeaderMap,
    body: Result<Json<ProcessRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<UploadBody>), ApiError> {
    let UploadDetails { upload, .. } = api
        .store
        .upload(&api_key.id, &id)
        .await?
        .ok_or_else(no_such_upload)?;
    let idempotency_key = idempotency_key(&headers)?;
    let Json(ProcessRequest { recipe }) = body?;
    // The configuration of the API key can have changed since it created the upload.
    permitted_bucket(&api, &api_key, &upload.bucket, &upload.key)?;

    let request_hash = hash(&Identity {
        upload_id: &id,
        recipe: &recipe,
    });
    let repeated = api
        .store
        .find_repeated_process_request(&api_key.id, &idempotency_key, &request_hash)
        .await?;
    let outcome = if let Some(outcome) = repeated {
        outcome
    } else {
        // The database decides this again. Here it comes before what is wrong with the recipe.
        if upload.status != UploadStatus::Completed {
            return Err(upload_not_completed());
        }
        if upload.deleted_at.is_some() {
            return Err(ApiError::upload_deleted());
        }
        let jobs = new_jobs(named_recipe(&recipe, &api.recipes)?, &upload.content_type)?;
        let request = NewProcessRequest {
            api_key_id: api_key.id.clone(),
            idempotency_key,
            request_hash,
            upload_id: id.clone(),
            recipe,
            jobs,
        };
        api.store.process_upload(request).await?
    };
    let status = match outcome {
        ProcessOutcome::Started => StatusCode::ACCEPTED,
        ProcessOutcome::Repeated => StatusCode::OK,
        ProcessOutcome::IdempotencyConflict => return Err(idempotency_conflict()),
        ProcessOutcome::NotFound => return Err(no_such_upload()),
        ProcessOutcome::NotCompleted => return Err(upload_not_completed()),
        ProcessOutcome::UploadDeleted => return Err(ApiError::upload_deleted()),
        ProcessOutcome::JobPending => {
            return Err(ApiError::conflict(
                "job_pending",
                "a job with the name of one in the recipe has not ended yet",
            ));
        }
    };
    Ok((status, describe(&api, &api_key, &id).await?))
}

fn upload_not_completed() -> ApiError {
    not_completed("only the file of a completed upload can be processed")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stored hashes are compared with those of later versions.
    #[test]
    fn keeps_hashes_stable() {
        let identity = Identity {
            upload_id: "upl_1",
            recipe: "photo",
        };
        assert_eq!(
            serde_json::to_string(&identity).unwrap(),
            r#"{"upload_id":"upl_1","recipe":"photo"}"#
        );
    }
}
