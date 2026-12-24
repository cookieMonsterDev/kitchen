//! Looks at the stored file of an upload and compares it with what the upload promised.

use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, SemaphorePermit, TryAcquireError};

use super::signatures::{HEAD_BYTES, conflicts};
use crate::{
    config::Provider,
    content_type::essence,
    model::{File, Rejection, Upload},
    storage::{Bucket, StorageError, StoredFile},
};

#[derive(Debug)]
pub enum Finding {
    /// The bucket has no file at the key.
    Absent,
    /// The file is large, and too many of them are being read already.
    Postponed,
    Verified(File),
    Rejected(Rejection),
}

/// Reads a large file to its end only with a permit of `large_file_reads`.
pub async fn inspect(
    bucket: &Bucket,
    upload: &Upload,
    large_file_reads: &Semaphore,
) -> Result<Finding, StorageError> {
    match compare(bucket, upload, large_file_reads).await {
        // The app could not read the file either.
        Err(error @ StorageError::Unreadable) => {
            let rejection = rejection("unreadable", error.to_string());
            Ok(Finding::Rejected(rejection))
        }
        result => result,
    }
}

async fn compare(
    bucket: &Bucket,
    upload: &Upload,
    large_file_reads: &Semaphore,
) -> Result<Finding, StorageError> {
    let Some(mut stored) = bucket.stat(&upload.key).await? else {
        return Ok(Finding::Absent);
    };
    let head = read_head(bucket, upload, &stored).await?;
    let provider = bucket.config.provider;
    let mut verdict = verify(provider, upload, &stored, &head);
    let needs_checksum = upload.checksum_sha256.is_some() && stored.checksum_sha256.is_none();
    if verdict.is_ok() && needs_checksum {
        let Ok(_permit) = admit_read(stored.size, large_file_reads) else {
            return Ok(Finding::Postponed);
        };
        stored.checksum_sha256 = Some(compute_checksum(bucket, upload, &stored).await?);
        verdict = verify(provider, upload, &stored, &head);
    }
    Ok(match verdict {
        Ok(()) => Finding::Verified(File {
            size: stored.size,
            content_type: upload.content_type.clone(),
            checksum_sha256: stored.checksum_sha256,
            version: stored.version,
            media: None,
        }),
        Err(rejection) => Finding::Rejected(rejection),
    })
}

/// Reading a file up to this size takes about as long as the other requests of a check.
const MAX_QUICK_READ_BYTES: u64 = 16 * 1024 * 1024;

/// Fails instead of waiting for a permit, which would keep the place of another check.
fn admit_read(
    bytes: u64,
    large_file_reads: &Semaphore,
) -> Result<Option<SemaphorePermit<'_>>, TryAcquireError> {
    if bytes <= MAX_QUICK_READ_BYTES {
        return Ok(None);
    }
    large_file_reads.try_acquire().map(Some)
}

/// Means only "unknown". SeaweedFS then reports a type it guesses from the key. Everywhere but
/// at Azure the URL has enforced the type, so the reported one need not be compared.
const UNKNOWN_TYPE: &str = "application/octet-stream";

/// Reports the first difference between a file and its promise. A property the provider
/// does not report is not compared.
fn verify(
    provider: Provider,
    upload: &Upload,
    stored: &StoredFile,
    head: &[u8],
) -> Result<(), Rejection> {
    if stored.size != upload.size {
        return Err(rejection(
            "size_mismatch",
            format!(
                "the file has {} bytes instead of {}",
                stored.size, upload.size
            ),
        ));
    }
    let promised_type = &upload.content_type;
    let is_compared =
        provider == Provider::Azure || essence(promised_type).as_deref() != Some(UNKNOWN_TYPE);
    if is_compared
        && let Some(stored_type) = &stored.content_type
        && essence(stored_type) != essence(promised_type)
    {
        return Err(rejection(
            "content_type_mismatch",
            format!("the file is stored as {stored_type:?} instead of {promised_type:?}"),
        ));
    }
    if conflicts(promised_type, head) {
        return Err(rejection(
            "content_mismatch",
            format!("the contents of the file are not {promised_type:?}"),
        ));
    }
    if let (Some(promised), Some(actual)) = (&upload.checksum_sha256, &stored.checksum_sha256)
        && promised != actual
    {
        return Err(rejection(
            "checksum_mismatch",
            format!("the SHA-256 checksum of the file is {actual} instead of {promised}"),
        ));
    }
    Ok(())
}

fn rejection(code: &str, message: String) -> Rejection {
    Rejection {
        code: code.to_owned(),
        message,
    }
}

async fn read_head(
    bucket: &Bucket,
    upload: &Upload,
    stored: &StoredFile,
) -> Result<Vec<u8>, StorageError> {
    // Providers refuse to read a range of an empty file.
    if stored.size == 0 {
        return Ok(Vec::new());
    }
    bucket
        .read(&upload.key, &stored.version, Some(HEAD_BYTES))
        .await?
        .try_fold(Vec::new(), async |mut head, chunk| {
            head.extend_from_slice(&chunk);
            Ok(head)
        })
        .await
}

async fn compute_checksum(
    bucket: &Bucket,
    upload: &Upload,
    stored: &StoredFile,
) -> Result<String, StorageError> {
    let chunks = bucket.read(&upload.key, &stored.version, None).await?;
    let (hasher, size) = chunks
        .try_fold((Sha256::new(), 0), async |(mut hasher, size), chunk| {
            hasher.update(&chunk);
            Ok((hasher, size + chunk.len() as u64))
        })
        .await?;
    // The checksum of a part would reject, and so delete, a good file.
    if size != stored.size {
        return Err(StorageError::Unavailable(format!(
            "it sent {size} of {} bytes",
            stored.size
        )));
    }
    Ok(BASE64_STANDARD.encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{checks::testing::upload, model::FileVersion};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn stored(upload: &Upload) -> StoredFile {
        StoredFile {
            size: upload.size,
            content_type: Some(upload.content_type.clone()),
            checksum_sha256: upload.checksum_sha256.clone(),
            version: FileVersion {
                etag: "\"1\"".to_owned(),
                version_id: None,
            },
        }
    }

    fn verify_at_garage(
        upload: &Upload,
        stored: &StoredFile,
        head: &[u8],
    ) -> Result<(), Rejection> {
        verify(Provider::Garage, upload, stored, head)
    }

    #[test]
    fn only_large_files_need_a_permit() {
        let permits = Semaphore::new(1);
        let large = MAX_QUICK_READ_BYTES + 1;
        let _permit = admit_read(large, &permits).unwrap().unwrap();
        assert!(admit_read(large, &permits).is_err());
        assert!(
            admit_read(MAX_QUICK_READ_BYTES, &permits)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn accepts_a_file_as_promised() {
        let upload = upload();
        assert_eq!(verify_at_garage(&upload, &stored(&upload), PNG), Ok(()));
        let sparse = StoredFile {
            content_type: Some("Image/PNG; charset=binary".to_owned()),
            checksum_sha256: None,
            ..stored(&upload)
        };
        assert_eq!(verify_at_garage(&upload, &sparse, b""), Ok(()));
        let unreported = StoredFile {
            content_type: None,
            ..sparse
        };
        assert_eq!(verify_at_garage(&upload, &unreported, PNG), Ok(()));
    }

    #[test]
    fn accepts_a_reported_checksum_that_was_not_promised() {
        let mut upload = upload();
        let stored = stored(&upload);
        upload.checksum_sha256 = None;
        assert_eq!(verify_at_garage(&upload, &stored, PNG), Ok(()));
    }

    #[test]
    fn accepts_a_guessed_type_for_an_unknown_one_except_at_azure() {
        let mut upload = upload();
        upload.content_type = "application/octet-stream".to_owned();
        let guessed = StoredFile {
            content_type: Some("text/plain".to_owned()),
            ..stored(&upload)
        };
        let verify_at = |provider| verify(provider, &upload, &guessed, b"hello");
        assert_eq!(verify_at(Provider::Seaweedfs), Ok(()));
        let rejection = verify_at(Provider::Azure).unwrap_err();
        assert_eq!(rejection.code, "content_type_mismatch");
    }

    #[test]
    fn reports_the_first_problem() {
        let upload = upload();
        let mut stored = StoredFile {
            size: 0,
            content_type: Some("text/html".to_owned()),
            checksum_sha256: Some("other".to_owned()),
            ..stored(&upload)
        };
        let code = |stored: &StoredFile, head| {
            let rejection = verify_at_garage(&upload, stored, head).unwrap_err();
            rejection.code
        };
        assert_eq!(code(&stored, b"%PDF-"), "size_mismatch");
        stored.size = upload.size;
        assert_eq!(code(&stored, b"%PDF-"), "content_type_mismatch");
        stored.content_type = Some(upload.content_type.clone());
        assert_eq!(code(&stored, b"%PDF-"), "content_mismatch");
        assert_eq!(code(&stored, PNG), "checksum_mismatch");
    }
}
