//! Uploads for the tests of this module.

use crate::{
    model::{Upload, UploadStatus},
    store::{CreateOutcome, Store},
    testing::{NO_LIMITS, new_upload},
};

pub fn upload() -> Upload {
    let new = new_upload("a.png");
    Upload {
        id: new.id,
        bucket: new.bucket,
        key: new.key,
        content_type: new.content_type,
        size: new.size,
        checksum_sha256: Some("promised".to_owned()),
        owner: new.owner,
        external_id: new.external_id,
        recipe: new.recipe,
        metadata: new.metadata,
        multipart: new.multipart,
        traceparent: new.traceparent,
        status: UploadStatus::Pending,
        created_at: new.created_at,
        expires_at: new.expires_at,
        checks_end_at: new.checks_end_at,
        tries: 1,
        file: None,
        rejection: None,
        finished_at: None,
    }
}

/// Records a pending upload whose first scheduled check is due, and returns its ID.
pub async fn create(store: &Store, key: &str) -> String {
    let upload = new_upload(key);
    let id = upload.id.clone();
    let outcome = store.create_upload(upload, NO_LIMITS).await.unwrap();
    assert!(matches!(outcome, CreateOutcome::Created(_)));
    id
}
