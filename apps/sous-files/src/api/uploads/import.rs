//! Imports a file that is in the bucket already. It belongs to somebody else until the upload is
//! recorded, so nothing here may store or delete anything in the bucket.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tracing::info;

use super::{
    UploadBody, check_bucket_limits, current_second, key_taken, permitted_bucket, recorded,
    request::{
        hash, idempotency_key, new_jobs, resolve_recipe, traceparent, validate_file,
        validate_record,
    },
};
use crate::{
    api::{Api, error::ApiError},
    checks::{ImportFinding, inspect_for_import},
    config::ApiKey,
    model::{File, Metadata, NewJob, NewUpload, Upload, UploadStatus, new_id, outputs_prefix},
    recipes::Recipes,
    storage::{Bucket, MAX_LISTED_KEYS, StorageError},
    store::NewImport,
    telemetry::current_traceparent,
    webhooks::completion_events,
};

/// The body of a request to import a file.
///
/// Its hash is stored like that of [`super::CreateRequest`], so the same rules apply to its fields.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    bucket: String,
    key: String,
    /// Without it, the bucket tells the content type.
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    external_id: Option<String>,
    #[serde(default, skip_serializing_if = "Metadata::is_empty")]
    metadata: Metadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    recipe: Option<String>,
}

pub async fn import(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    headers: HeaderMap,
    body: Result<Json<ImportRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<UploadBody>), ApiError> {
    let idempotency_key = idempotency_key(&headers)?;
    let Json(request) = body?;
    validate_file(&request.key, request.content_type.as_deref())?;
    let external_id = request.external_id.as_deref();
    validate_record(&request.owner, external_id, &request.metadata)?;
    let bucket = permitted_bucket(&api, &api_key, &request.bucket, &request.key)?;

    let request_hash = hash(&request);
    let find_outcome = || {
        let file = (&*request.bucket, &*request.key);
        let store = &api.store;
        store.find_import_outcome(&api_key.id, &idempotency_key, &request_hash, file)
    };
    // Before the bucket, so that nobody learns anything about the file of another upload.
    let outcome = match find_outcome().await? {
        Some(outcome) => outcome,
        None => match check_file(bucket, &request, &api.recipes).await {
            Ok(checked) => {
                let traceparent = current_traceparent().or_else(|| traceparent(&headers));
                let import = new_import(
                    request,
                    checked,
                    api_key.id.clone(),
                    idempotency_key,
                    request_hash,
                    traceparent,
                );
                api.store.import_upload(import).await?
            }
            // Another request for the file can have succeeded since, and its jobs have stored
            // outputs.
            Err(error) => find_outcome().await?.ok_or(error)?,
        },
    };
    let (status, upload) = recorded(outcome)?;
    if status == StatusCode::CREATED {
        info!(upload_id = upload.id, "imported a file");
    }
    let details = api.store.upload(&api_key.id, &upload.id).await?;
    // That of a repeated request can be so old that it was deleted since. Its key stays taken.
    let details = details.ok_or_else(key_taken)?;
    Ok((status, Json(details.into())))
}

/// What the bucket and the configuration say about the file of a request.
struct CheckedFile {
    file: File,
    recipe: Option<String>,
    jobs: Vec<NewJob>,
}

async fn check_file(
    bucket: &Bucket,
    request: &ImportRequest,
    recipes: &Recipes,
) -> Result<CheckedFile, ApiError> {
    let file = verified_file(bucket, request).await?;
    check_bucket_limits(&bucket.config, file.size, &file.content_type)?;
    let recipe = resolve_recipe(request.recipe.as_deref(), &file.content_type, recipes)?;
    let jobs = recipe.map(|recipe| new_jobs(recipe, &file.content_type));
    let jobs = jobs.transpose()?.unwrap_or_default();
    if has_outputs(bucket, &request.key).await? {
        return Err(ApiError::conflict(
            "outputs_exist",
            "the bucket has files under <key>.outputs/, which jobs could overwrite",
        ));
    }
    Ok(CheckedFile {
        file,
        recipe: recipe.map(|recipe| recipe.name.clone()),
        jobs,
    })
}

fn new_import(
    request: ImportRequest,
    checked: CheckedFile,
    api_key_id: String,
    idempotency_key: String,
    request_hash: String,
    traceparent: Option<String>,
) -> NewImport {
    let CheckedFile { file, recipe, jobs } = checked;
    let created_at = current_second();
    let upload = NewUpload {
        id: new_id("upl"),
        api_key_id,
        idempotency_key,
        request_hash,
        bucket: request.bucket,
        key: request.key,
        content_type: file.content_type.clone(),
        size: file.size,
        checksum_sha256: None,
        owner: request.owner,
        external_id: request.external_id,
        recipe,
        metadata: request.metadata,
        multipart: None,
        traceparent,
        created_at,
        expires_at: created_at,
        // This upload has no URL that can store the file again after a deletion. The store knows
        // whether an earlier upload had one.
        checks_end_at: Timestamp::UNIX_EPOCH,
        first_check_at: created_at,
    };
    let completed = Upload {
        status: UploadStatus::Completed,
        file: Some(file.clone()),
        ..upload.clone().into()
    };
    let events = completion_events(&completed, &jobs);
    NewImport {
        upload,
        file,
        jobs,
        events,
    }
}

async fn verified_file(bucket: &Bucket, request: &ImportRequest) -> Result<File, ApiError> {
    let content_type = request.content_type.as_deref();
    match inspect_for_import(bucket, &request.key, content_type).await? {
        ImportFinding::Verified(file) => Ok(file),
        ImportFinding::Rejected(rejection) => Err(rejection.into()),
        ImportFinding::Absent => Err(ApiError::unprocessable(
            "file_not_found",
            "the bucket has no file with this key",
        )),
        ImportFinding::Untyped => Err(ApiError::invalid_request(
            "content_type must be given, because the bucket does not know it",
        )),
    }
}

/// Whether files are where the jobs would store theirs. A deletion of the upload would remove them
/// too.
async fn has_outputs(bucket: &Bucket, key: &str) -> Result<bool, StorageError> {
    let prefix = outputs_prefix(key);
    let mut page = None;
    loop {
        let listed = bucket.list(&prefix, page.as_deref(), MAX_LISTED_KEYS);
        let listed = listed.await?;
        if !listed.keys.is_empty() || listed.unusable > 0 {
            return Ok(true);
        }
        page = listed.next;
        if page.is_none() {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Stored hashes are compared with those of later versions.
    #[test]
    fn keeps_hashes_stable() {
        let request = |body| serde_json::from_value::<ImportRequest>(body).unwrap();
        let plain = json!({ "bucket": "photos", "key": "ann/cat.png", "owner": "ann" });
        assert_eq!(
            serde_json::to_string(&request(plain.clone())).unwrap(),
            r#"{"bucket":"photos","key":"ann/cat.png","owner":"ann"}"#
        );
        let mut full = plain;
        full["content_type"] = json!("image/png");
        full["external_id"] = json!("7");
        full["metadata"] = json!({ "album": 1 });
        full["recipe"] = json!("photo");
        assert_eq!(
            serde_json::to_string(&request(full)).unwrap(),
            r#"{"bucket":"photos","key":"ann/cat.png","content_type":"image/png","owner":"ann","external_id":"7","metadata":{"album":1},"recipe":"photo"}"#
        );
    }
}
