mod download;
mod import;
mod process;
mod request;

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::{
    Api,
    error::ApiError,
    id::Id,
    lists::{cursor, page_request},
};
use crate::{
    config::{ApiKey, BucketConfig},
    model::{Event, File, Job, Metadata, NewUpload, Rejection, Upload, UploadStatus, new_id},
    storage::{Bucket, PresignedRequest, PutConditions},
    store::{CreateOutcome, DeletedUpload, StoreError, UploadDetails, UploadFilter, WaitingLimits},
    telemetry::current_traceparent,
    webhooks::upload_event,
};
use request::{idempotency_key, traceparent};

pub use download::download;
pub use import::import;
pub use process::process;
pub use request::{CreateRequest, check_name};

/// Waiting uploads end when their files arrive or the grace period ends, which takes a while.
const WAITING_RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Serialize)]
pub struct UploadBody {
    id: String,
    status: UploadStatus,
    bucket: String,
    key: String,
    content_type: String,
    size: u64,
    checksum_sha256: Option<String>,
    owner: String,
    external_id: Option<String>,
    recipe: Option<String>,
    metadata: Metadata,
    created_at: Timestamp,
    expires_at: Timestamp,
    finished_at: Option<Timestamp>,
    deleted_at: Option<Timestamp>,
    file: Option<File>,
    rejection: Option<Rejection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<PresignedRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multipart: Option<PresignedParts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    jobs: Option<Vec<Job>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    events: Option<Vec<Event>>,
}

/// What a client must send to store a file in parts.
#[derive(Serialize)]
struct PresignedParts {
    part_size: u64,
    parts: Vec<PresignedRequest>,
}

impl From<Upload> for UploadBody {
    fn from(upload: Upload) -> Self {
        Self {
            id: upload.id,
            status: upload.status,
            bucket: upload.bucket,
            key: upload.key,
            content_type: upload.content_type,
            size: upload.size,
            checksum_sha256: upload.checksum_sha256,
            owner: upload.owner,
            external_id: upload.external_id,
            recipe: upload.recipe,
            metadata: upload.metadata,
            created_at: upload.created_at,
            expires_at: upload.expires_at,
            finished_at: upload.finished_at,
            deleted_at: upload.deleted_at,
            file: upload.file,
            rejection: upload.rejection,
            request: None,
            multipart: None,
            jobs: None,
            events: None,
        }
    }
}

impl From<UploadDetails> for UploadBody {
    fn from(details: UploadDetails) -> Self {
        Self {
            jobs: Some(details.jobs),
            events: Some(details.events),
            ..details.upload.into()
        }
    }
}

pub async fn create(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    headers: HeaderMap,
    body: Result<Json<CreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<UploadBody>), ApiError> {
    let idempotency_key = idempotency_key(&headers)?;
    let Json(request) = body?;
    request.validate()?;
    let bucket = permitted_bucket(&api, &api_key, &request.bucket, &request.key)?;

    let request_hash = request.hash();
    let find_repeated_request = || {
        let store = &api.store;
        store.find_repeated_request(&api_key.id, &idempotency_key, &request_hash)
    };
    if let Some(outcome) = find_repeated_request().await? {
        return answer(outcome, bucket);
    }
    // Only now, so that a repeated request succeeds even if a limit or recipe has changed.
    check_bucket_limits(&bucket.config, request.size, &request.content_type)?;
    let max_put_bytes = bucket.config.provider.max_put_bytes();
    if request.size > max_put_bytes && !request.multipart {
        return Err(ApiError::unprocessable(
            "multipart_required",
            format!("a file of more than {max_put_bytes} bytes needs \"multipart\": true"),
        ));
    }
    let recipe = request.resolve_recipe(&api.recipes)?;
    if bucket.is_taken(&request.key).await? {
        // The same request can have succeeded since, and its client has sent this file.
        let repeated = find_repeated_request().await?;
        return answer(repeated.unwrap_or(CreateOutcome::KeyTaken), bucket);
    }
    let multipart = if request.multipart {
        let start = bucket.start_multipart(&request.key, &request.content_type, request.size);
        Some(start.await?)
    } else {
        None
    };

    let created_at = current_second();
    let expires_at = created_at + api.uploads.url_lifetime;
    let upload = NewUpload {
        id: new_id("upl"),
        api_key_id: api_key.id.clone(),
        idempotency_key,
        request_hash,
        bucket: request.bucket,
        key: request.key,
        content_type: request.content_type,
        size: request.size,
        checksum_sha256: request.checksum_sha256,
        owner: request.owner,
        external_id: request.external_id,
        recipe,
        metadata: request.metadata,
        multipart,
        traceparent: current_traceparent().or_else(|| traceparent(&headers)),
        created_at,
        expires_at,
        checks_end_at: expires_at + api.uploads.grace_period,
        first_check_at: created_at + api.uploads.first_check_after,
    };
    let limits = WaitingLimits {
        per_api_key: api_key.max_waiting_uploads,
        per_owner: api_key.max_waiting_uploads_per_owner,
    };
    let key = upload.key.clone();
    let multipart = upload.multipart.clone();
    let outcome = api.store.create_upload(upload, limits).await;
    // A repeated request returns the URLs of the parts of an upload that is stored after all.
    let may_be_stored = matches!(
        outcome,
        Ok(CreateOutcome::Created(_)) | Err(StoreError::Unconfirmed(_))
    );
    if let Some(multipart) = multipart
        && !may_be_stored
    {
        let aborted = bucket.abort_multipart(&key, &multipart).await;
        if let Err(error) = aborted {
            warn!(%error, "cannot abort the multipart upload of a refused request");
        }
    }
    answer(outcome?, bucket)
}

fn answer(
    outcome: CreateOutcome,
    bucket: &Bucket,
) -> Result<(StatusCode, Json<UploadBody>), ApiError> {
    let (status, upload) = recorded(outcome)?;
    Ok((status, Json(with_request(upload, bucket))))
}

/// The upload that a request created, now or before.
fn recorded(outcome: CreateOutcome) -> Result<(StatusCode, Upload), ApiError> {
    match outcome {
        CreateOutcome::Created(upload) => Ok((StatusCode::CREATED, *upload)),
        CreateOutcome::Repeated(upload) => Ok((StatusCode::OK, *upload)),
        CreateOutcome::IdempotencyConflict => Err(idempotency_conflict()),
        CreateOutcome::KeyTaken => Err(key_taken()),
        CreateOutcome::TooManyWaiting => Err(ApiError::too_many(
            "too_many_waiting_uploads",
            "this API key or owner has too many uploads waiting for a file",
            WAITING_RETRY_AFTER,
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    status: Option<UploadStatus>,
    bucket: Option<String>,
    owner: Option<String>,
    external_id: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Serialize)]
pub struct UploadList {
    uploads: Vec<UploadBody>,
    next_cursor: Option<String>,
}

pub async fn list(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    request: Result<Query<ListRequest>, QueryRejection>,
) -> Result<Json<UploadList>, ApiError> {
    let Query(request) = request?;
    let page = page_request("upl", request.limit, request.cursor.as_deref())?;
    check_name("bucket", request.bucket.as_deref())?;
    check_name("owner", request.owner.as_deref())?;
    check_name("external_id", request.external_id.as_deref())?;
    let filter = UploadFilter {
        status: request.status,
        bucket: request.bucket,
        owner: request.owner,
        external_id: request.external_id,
    };
    let _slot = api.admission.take_list_slot(&api_key)?;
    let page = api.store.list_uploads(&api_key.id, filter, page).await?;
    Ok(Json(UploadList {
        uploads: page.items.into_iter().map(UploadBody::from).collect(),
        next_cursor: page.next.as_deref().map(cursor),
    }))
}

pub async fn read(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    Id(id): Id,
) -> Result<Json<UploadBody>, ApiError> {
    describe(&api, &api_key, &id).await
}

/// An upload with its jobs and events.
async fn describe(api: &Api, api_key: &ApiKey, id: &str) -> Result<Json<UploadBody>, ApiError> {
    let details = api.store.upload(&api_key.id, id).await?;
    Ok(Json(details.ok_or_else(no_such_upload)?.into()))
}

pub async fn check(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    Id(id): Id,
) -> Result<(StatusCode, Json<UploadBody>), ApiError> {
    let upload = api
        .store
        .request_check(&api_key.id, &id)
        .await?
        .ok_or_else(no_such_upload)?;
    Ok((StatusCode::ACCEPTED, Json(upload.into())))
}

pub async fn delete(
    State(api): State<Arc<Api>>,
    Extension(api_key): Extension<Arc<ApiKey>>,
    Id(id): Id,
) -> Result<(StatusCode, Json<UploadBody>), ApiError> {
    let DeletedUpload { upload, is_done } = api
        .store
        .delete_upload(&api_key.id, &id, api.lease_duration, upload_event)
        .await?
        .ok_or_else(no_such_upload)?;
    // For an expired upload, the check that found no file has done this, unless the bucket failed. No
    // further check can do it, because an older node would delete the file at the key as well.
    if let Some(multipart) = &upload.multipart
        && is_done
        && upload.is_cancelled()
        && let Some(bucket) = api.buckets.get(&upload.bucket)
    {
        let aborted = bucket.abort_multipart(&upload.key, multipart).await;
        if let Err(error) = aborted {
            warn!(upload_id = upload.id, %error, "cannot abort a multipart upload");
        }
    }
    let status = if is_done {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(upload.into())))
}

/// The bucket with this alias, if the API key may use it and this key in it.
fn permitted_bucket<'a>(
    api: &'a Api,
    api_key: &ApiKey,
    alias: &str,
    key: &str,
) -> Result<&'a Bucket, ApiError> {
    let prefixes = &api_key.key_prefixes;
    let is_permitted = api_key.buckets.contains(alias)
        && (prefixes.is_empty() || prefixes.iter().any(|prefix| key.starts_with(prefix)));
    match api.buckets.get(alias) {
        Some(bucket) if is_permitted => Ok(bucket),
        _ => Err(ApiError::forbidden()),
    }
}

fn check_bucket_limits(
    bucket: &BucketConfig,
    size: u64,
    content_type: &str,
) -> Result<(), ApiError> {
    if size > bucket.max_file_bytes {
        let limit = bucket.max_file_bytes;
        return Err(ApiError::unprocessable(
            "file_too_large",
            format!("size must be at most {limit} for this bucket"),
        ));
    }
    let is_accepted = bucket.content_types.is_empty()
        || bucket
            .content_types
            .iter()
            .any(|pattern| pattern.matches(content_type));
    if !is_accepted {
        return Err(ApiError::unprocessable(
            "content_type_not_allowed",
            "this bucket does not accept the content_type",
        ));
    }
    Ok(())
}

/// Presigned URLs count their lifetime in seconds from a time in whole seconds.
fn current_second() -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second()).expect("the current time is in range")
}

/// Adds what the client must send, while it can still do so. It is signed with the times of
/// the record, so a repeated request gets the same URLs.
fn with_request(upload: Upload, bucket: &Bucket) -> UploadBody {
    let is_usable = upload.status == UploadStatus::Pending && Timestamp::now() < upload.expires_at;
    if !is_usable {
        return upload.into();
    }
    let (key, size, signed_at) = (&upload.key, upload.size, upload.created_at);
    let lifetime = upload.expires_at.duration_since(signed_at).unsigned_abs();
    let (request, multipart) = if let Some(multipart) = &upload.multipart {
        let parts = PresignedParts {
            part_size: multipart.part_size,
            parts: bucket.presign_parts(key, multipart, size, signed_at, lifetime),
        };
        (None, Some(parts))
    } else {
        let conditions = PutConditions {
            content_type: &upload.content_type,
            size,
            checksum_sha256: upload.checksum_sha256.as_deref(),
        };
        let request = bucket.presign_put(key, conditions, signed_at, lifetime);
        (Some(request), None)
    };
    UploadBody {
        request,
        multipart,
        ..upload.into()
    }
}

fn idempotency_conflict() -> ApiError {
    ApiError::conflict(
        "idempotency_conflict",
        "the Idempotency-Key was used for a different request",
    )
}

fn not_completed(message: &'static str) -> ApiError {
    ApiError::conflict("upload_not_completed", message)
}

fn key_taken() -> ApiError {
    ApiError::conflict("key_taken", "another file or upload has this key")
}

fn no_such_upload() -> ApiError {
    ApiError::not_found("no such upload")
}
