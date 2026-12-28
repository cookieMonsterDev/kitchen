//! Looks at the stored file of an upload and compares it with what the upload promised.

use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use tokio::{sync::Semaphore, time::timeout};

use super::signatures::{HEAD_BYTES, can_conflict, conflicts};
use crate::{
    config::Provider,
    content_type::essence,
    model::{File, Rejection, Upload},
    storage::{ANSWER_TIMEOUT, Bucket, StorageError, StoredFile},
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

/// What the bucket has at a key for which no upload has promised a file.
#[derive(Debug)]
pub enum ImportFinding {
    Absent,
    /// Neither the caller nor the bucket knows the content type.
    Untyped,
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
        // A rejection deletes the file. Only at Azure can the client be the one who made it
        // unreadable. Elsewhere it is the owner of the bucket, who can also undo it.
        Err(StorageError::Unreadable) if bucket.config.provider == Provider::Azure => {
            Ok(Finding::Rejected(unreadable()))
        }
        result => result,
    }
}

/// Checks a file like [`inspect`], but takes its size as it is, and its content type too when the
/// caller names none. It only reads.
pub async fn inspect_for_import(
    bucket: &Bucket,
    key: &str,
    content_type: Option<&str>,
) -> Result<ImportFinding, StorageError> {
    match compare_for_import(bucket, key, content_type).await {
        Err(StorageError::Unreadable) => Ok(ImportFinding::Rejected(unreadable())),
        result => result,
    }
}

async fn compare_for_import(
    bucket: &Bucket,
    key: &str,
    content_type: Option<&str>,
) -> Result<ImportFinding, StorageError> {
    let Some(mut stored) = bucket.stat(key).await? else {
        return Ok(ImportFinding::Absent);
    };
    // Something like `png` tells a browser nothing either.
    stored.content_type = stored.content_type.filter(|stored| stored.contains('/'));
    let Some(content_type) = content_type
        .or(stored.content_type.as_deref())
        .map(str::to_owned)
    else {
        return Ok(ImportFinding::Untyped);
    };
    if essence(&content_type).is_none() {
        let message = format!("the file is stored as {content_type:?}, which is no content type");
        return Ok(ImportFinding::Rejected(rejection(
            "content_type_mismatch",
            message,
        )));
    }
    if stored.content_type.as_deref().is_some_and(is_unknown_type)
        || !is_type_reliable(bucket.config.provider, &content_type)
    {
        stored.content_type = None;
    }
    if let Err(rejection) = verify_type(&content_type, &stored) {
        return Ok(ImportFinding::Rejected(rejection));
    }
    if can_conflict(&content_type) {
        let start = read_head(bucket, key, &stored).await?;
        if let Err(rejection) = verify_contents(&content_type, &start) {
            return Ok(ImportFinding::Rejected(rejection));
        }
    }
    Ok(ImportFinding::Verified(File {
        size: stored.size,
        content_type,
        checksum_sha256: stored.checksum_sha256,
        version: stored.version,
        media: None,
    }))
}

async fn compare(
    bucket: &Bucket,
    upload: &Upload,
    large_file_reads: &Semaphore,
) -> Result<Finding, StorageError> {
    let Some(mut stored) = bucket.stat(&upload.key).await? else {
        return Ok(Finding::Absent);
    };
    if !is_type_reliable(bucket.config.provider, &upload.content_type) {
        stored.content_type = None;
    }
    if let Err(rejection) = verify_properties(upload, &stored) {
        return Ok(Finding::Rejected(rejection));
    }

    let needs_checksum = upload.checksum_sha256.is_some() && stored.checksum_sha256.is_none();
    let is_small = stored.size <= MAX_QUICK_READ_BYTES;
    // One request gets both the start and the checksum of a small file.
    let start = if needs_checksum && is_small {
        let (start, checksum) = read_whole(bucket, upload, &stored).await?;
        stored.checksum_sha256 = Some(checksum);
        start
    } else if can_conflict(&upload.content_type) {
        read_head(bucket, &upload.key, &stored).await?
    } else {
        Vec::new()
    };
    if let Err(rejection) = verify_contents(&upload.content_type, &start) {
        return Ok(Finding::Rejected(rejection));
    }

    if needs_checksum && !is_small {
        // Waiting for a permit would keep the place of another check.
        let Ok(_permit) = large_file_reads.try_acquire() else {
            return Ok(Finding::Postponed);
        };
        let (_, checksum) = read_whole(bucket, upload, &stored).await?;
        stored.checksum_sha256 = Some(checksum);
    }
    if let Err(rejection) = verify_checksum(upload, &stored) {
        return Ok(Finding::Rejected(rejection));
    }
    Ok(Finding::Verified(File {
        size: stored.size,
        content_type: upload.content_type.clone(),
        checksum_sha256: stored.checksum_sha256,
        version: stored.version,
        media: None,
    }))
}

/// Reading a file up to this size takes about as long as the other requests of a check.
const MAX_QUICK_READ_BYTES: u64 = 16 * 1024 * 1024;

/// `application/octet-stream` means only "unknown". SeaweedFS then reports a type it guesses from
/// the key. That is no loss where the URL has enforced the type already.
fn is_type_reliable(provider: Provider, promised_type: &str) -> bool {
    !provider.enforces_content_type()
        || essence(promised_type).as_deref() != Some("application/octet-stream")
}

/// Whether the type says nothing. Tools that copy files often store them like this.
fn is_unknown_type(stored_type: &str) -> bool {
    matches!(
        essence(stored_type).as_deref(),
        Some("application/octet-stream" | "binary/octet-stream")
    )
}

/// Compares what the provider reports about the file. A type that it does not report is not
/// compared, and a checksum only after the contents: those of another type are the better reason.
fn verify_properties(upload: &Upload, stored: &StoredFile) -> Result<(), Rejection> {
    if stored.size != upload.size {
        return Err(rejection(
            "size_mismatch",
            format!(
                "the file has {} bytes instead of {}",
                stored.size, upload.size
            ),
        ));
    }
    verify_type(&upload.content_type, stored)
}

fn verify_type(promised_type: &str, stored: &StoredFile) -> Result<(), Rejection> {
    if let Some(stored_type) = &stored.content_type
        && essence(stored_type) != essence(promised_type)
    {
        return Err(rejection(
            "content_type_mismatch",
            format!("the file is stored as {stored_type:?} instead of {promised_type:?}"),
        ));
    }
    Ok(())
}

fn verify_contents(promised_type: &str, start: &[u8]) -> Result<(), Rejection> {
    if conflicts(promised_type, start) {
        return Err(rejection(
            "content_mismatch",
            format!("the contents of the file are not {promised_type:?}"),
        ));
    }
    Ok(())
}

fn verify_checksum(upload: &Upload, stored: &StoredFile) -> Result<(), Rejection> {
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

/// The app could not read the file either.
fn unreadable() -> Rejection {
    rejection("unreadable", StorageError::Unreadable.to_string())
}

fn rejection(code: &str, message: String) -> Rejection {
    Rejection {
        code: code.to_owned(),
        message,
    }
}

async fn read_head(
    bucket: &Bucket,
    key: &str,
    stored: &StoredFile,
) -> Result<Vec<u8>, StorageError> {
    // Providers refuse to read a range of an empty file.
    if stored.size == 0 {
        return Ok(Vec::new());
    }
    bucket
        .read(key, &stored.version, Some(HEAD_BYTES as u64))
        .await?
        .try_fold(Vec::new(), async |mut head, chunk| {
            head.extend_from_slice(&chunk);
            Ok(head)
        })
        .await
}

/// Returns at least the head of the file, and its checksum. Fails unless the bucket sends as
/// many bytes as it has reported: others, such as the page of a proxy, would reject, and so
/// delete, a good file.
async fn read_whole(
    bucket: &Bucket,
    upload: &Upload,
    stored: &StoredFile,
) -> Result<(Vec<u8>, String), StorageError> {
    // A bucket that hangs must not keep the place of another check for long.
    let answer = timeout(
        ANSWER_TIMEOUT,
        bucket.read(&upload.key, &stored.version, None),
    );
    let mut chunks = answer
        .await
        .map_err(|_| StorageError::Unavailable("it did not answer in time".to_owned()))??;
    let (mut start, mut hasher, mut size) = (Vec::new(), Sha256::new(), 0);
    while let Some(chunk) = chunks.try_next().await? {
        size += chunk.len() as u64;
        if size > stored.size {
            break;
        }
        if start.len() < HEAD_BYTES {
            start.extend_from_slice(&chunk);
        }
        hasher.update(&chunk);
    }
    if size != stored.size {
        return Err(StorageError::Unavailable(format!(
            "it sent {size} of {} bytes",
            stored.size
        )));
    }
    Ok((start, BASE64_STANDARD.encode(hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, Bytes},
        response::Response,
    };
    use kitchen_config::Secret;
    use tokio::{net::TcpListener, time::Instant};

    use super::*;
    use crate::{
        storage::testing::{ReceivedRequest, Requests, answering_bucket, scripted_bucket},
        testing::{bucket_config, file, upload, url_of},
    };

    const PDF: &str = "application/pdf";
    const UNKNOWN: &str = "application/octet-stream";
    const HEAD: &str = "HEAD";
    const START: &str = "GET bytes=0-511";
    const ALL: &str = "GET";

    fn sha256(bytes: &[u8]) -> String {
        BASE64_STANDARD.encode(Sha256::digest(bytes))
    }

    fn promise(content_type: &str, bytes: &[u8]) -> Upload {
        Upload {
            content_type: content_type.to_owned(),
            size: bytes.len() as u64,
            checksum_sha256: None,
            ..upload()
        }
    }

    fn promise_with_checksum(content_type: &str, bytes: &[u8]) -> Upload {
        Upload {
            checksum_sha256: Some(sha256(bytes)),
            ..promise(content_type, bytes)
        }
    }

    /// What a bucket has at the key.
    #[derive(Clone)]
    struct Stored {
        bytes: Bytes,
        content_type: Option<&'static str>,
        reported_checksum: Option<String>,
        /// Sent instead of `bytes` to who reads the whole file.
        sent: Option<Bytes>,
    }

    impl Stored {
        fn new(content_type: &'static str, bytes: impl Into<Bytes>) -> Self {
            Self {
                bytes: bytes.into(),
                content_type: Some(content_type),
                reported_checksum: None,
                sent: None,
            }
        }

        fn answer(&self, request: &ReceivedRequest) -> Response {
            let body = match (&self.sent, request.headers.get("range")) {
                (_, Some(_)) => self.bytes.slice(..self.bytes.len().min(HEAD_BYTES)),
                (Some(sent), None) if request.operation == ALL => sent.clone(),
                _ => self.bytes.clone(),
            };
            let mut response = Response::new(Body::from(body));
            let headers = response.headers_mut();
            headers.insert("etag", file().version.etag.parse().unwrap());
            if let Some(content_type) = self.content_type {
                headers.insert("content-type", content_type.parse().unwrap());
            }
            if let Some(checksum) = &self.reported_checksum {
                headers.insert("x-amz-checksum-sha256", checksum.parse().unwrap());
            }
            response
        }

        async fn start(self) -> (Bucket, Requests) {
            answering_bucket(Provider::Garage, move |request| self.answer(request)).await
        }
    }

    /// Returns the code of the rejection, or `None` for a verified file.
    async fn inspect_file(bucket: &Bucket, upload: &Upload) -> Option<String> {
        match inspect(bucket, upload, &Semaphore::new(1)).await.unwrap() {
            Finding::Verified(_) => None,
            Finding::Rejected(rejection) => Some(rejection.code),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_type_reported_for_an_unknown_one_counts_only_at_azure() {
        for (provider, promised_type, is_reliable) in [
            (Provider::Seaweedfs, UNKNOWN, false),
            (Provider::Seaweedfs, "image/png", true),
            (Provider::Azure, UNKNOWN, true),
        ] {
            assert_eq!(is_type_reliable(provider, promised_type), is_reliable);
        }
    }

    #[tokio::test]
    async fn accepts_a_file_as_promised() {
        let bytes = b"%PDF-1.7";
        let same_type = "Application/PDF; charset=binary";
        for content_type in [Some(PDF), Some(same_type), None] {
            for reported_checksum in [Some(sha256(bytes)), None] {
                let stored = Stored {
                    content_type,
                    reported_checksum: reported_checksum.clone(),
                    ..Stored::new(PDF, bytes.as_slice())
                };
                let (bucket, _) = stored.start().await;
                for upload in [promise(PDF, bytes), promise_with_checksum(PDF, bytes)] {
                    let finding = inspect(&bucket, &upload, &Semaphore::new(0)).await;
                    let Ok(Finding::Verified(verified)) = finding else {
                        panic!("{finding:?}");
                    };
                    let known = reported_checksum.clone().or(upload.checksum_sha256);
                    let expected = File {
                        size: 8,
                        content_type: PDF.to_owned(),
                        checksum_sha256: known,
                        ..file()
                    };
                    assert_eq!(verified, expected);
                }
            }
        }
    }

    /// With every combination of problems, for a checksum the provider reports or not.
    #[tokio::test]
    async fn reports_the_first_problem() {
        let promised = promise_with_checksum(PDF, b"%PDF-1.7");
        for problems in 0..16 {
            let has = |problem: u8| problems & (1 << problem) != 0;
            let (has_size, has_type, has_contents, has_checksum) = (has(0), has(1), has(2), has(3));
            let mut bytes = match (has_contents, has_checksum) {
                (true, _) => b"<html>ab".to_vec(),
                (false, true) => b"%PDF-1.4".to_vec(),
                (false, false) => b"%PDF-1.7".to_vec(),
            };
            if has_size {
                bytes.push(b'!');
            }
            let reported = if has_checksum { "other" } else { "%PDF-1.7" };
            let first = [
                (has_size, "size_mismatch"),
                (has_type, "content_type_mismatch"),
                (has_contents, "content_mismatch"),
                (has_checksum, "checksum_mismatch"),
            ]
            .into_iter()
            .find_map(|(has_problem, code)| has_problem.then_some(code));
            for reported_checksum in [None, Some(sha256(reported.as_bytes()))] {
                let stored = Stored {
                    reported_checksum,
                    ..Stored::new(if has_type { "text/html" } else { PDF }, bytes.clone())
                };
                let case = format!("{first:?} {:?}", stored.reported_checksum);
                let (bucket, requests) = stored.start().await;
                let code = inspect_file(&bucket, &promised).await;
                assert_eq!(code.as_deref(), first, "{case}");
                if has_size || has_type {
                    assert_eq!(requests.take_operations(), [HEAD], "{case}");
                }
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Checksum {
        Unpromised,
        Reported,
        Computed,
    }

    #[tokio::test]
    async fn asks_the_bucket_no_more_than_needed() {
        use Checksum::{Computed, Reported, Unpromised};
        let empty = Bytes::new();
        let small = Bytes::from_static(b"%PDF-1.7");
        let large = Bytes::from([&small[..], &vec![0; 16 << 20]].concat());
        let cases: [(_, _, _, _, &[&str]); _] = [
            ("empty", PDF, &empty, Unpromised, &[HEAD]),
            ("small", PDF, &small, Unpromised, &[HEAD, START]),
            ("large", PDF, &large, Unpromised, &[HEAD, START]),
            ("unknown", UNKNOWN, &small, Unpromised, &[HEAD]),
            ("small", PDF, &small, Reported, &[HEAD, START]),
            ("small", PDF, &small, Computed, &[HEAD, ALL]),
            ("large", PDF, &large, Computed, &[HEAD, START, ALL]),
            ("unknown", UNKNOWN, &small, Computed, &[HEAD, ALL]),
            ("large unknown", UNKNOWN, &large, Computed, &[HEAD, ALL]),
        ];
        for (name, content_type, bytes, checksum, expected) in cases {
            let case = format!("{name}, {checksum:?}");
            let sha256 = sha256(bytes);
            let upload = Upload {
                checksum_sha256: (checksum != Unpromised).then(|| sha256.clone()),
                ..promise(content_type, bytes)
            };
            let stored = Stored {
                reported_checksum: (checksum == Reported).then_some(sha256),
                ..Stored::new(content_type, bytes.clone())
            };
            let (bucket, requests) = stored.start().await;
            assert_eq!(inspect_file(&bucket, &upload).await, None, "{case}");

            let mut asked = Vec::new();
            for ReceivedRequest {
                operation, headers, ..
            } in requests.take()
            {
                if operation == ALL {
                    assert_eq!(headers["if-match"], file().version.etag, "{case}");
                }
                asked.push(match headers.get("range") {
                    Some(range) => format!("{operation} {}", range.to_str().unwrap()),
                    None => operation,
                });
            }
            assert_eq!(asked, expected, "{case}");
        }
    }

    #[tokio::test]
    async fn takes_an_existing_file_as_it_is() {
        const PNG: &str = "image/png";
        const PICTURE: &[u8] = b"\x89PNG\r\n\x1a\n";
        const PAGE: &str = "image/png,text/html";
        const UNTYPED: &str = "untyped";
        for (stored_type, asked_type, bytes, expected) in [
            (Some(PNG), None, PICTURE, Ok(PNG)),
            (Some(PNG), Some("Image/PNG"), PICTURE, Ok("Image/PNG")),
            (Some(UNKNOWN), None, PICTURE, Ok(UNKNOWN)),
            (Some(UNKNOWN), Some(PNG), PICTURE, Ok(PNG)),
            (Some("binary/octet-stream"), Some(PNG), PICTURE, Ok(PNG)),
            (Some(""), Some(PNG), PICTURE, Ok(PNG)),
            (Some("png"), Some(PNG), PICTURE, Ok(PNG)),
            (None, Some(PNG), PICTURE, Ok(PNG)),
            (Some(PNG), None, b"", Ok(PNG)),
            (None, None, PICTURE, Err(UNTYPED)),
            (Some("png"), None, PICTURE, Err(UNTYPED)),
            // A browser would run it as a page.
            (Some(PAGE), Some(PNG), PICTURE, Err("content_type_mismatch")),
            (Some(PAGE), None, PICTURE, Err("content_type_mismatch")),
            (Some(PNG), Some(PDF), PICTURE, Err("content_type_mismatch")),
            (Some("png"), Some(PDF), PICTURE, Err("content_mismatch")),
            (Some(PNG), None, b"%PDF-1.7", Err("content_mismatch")),
            (Some(UNKNOWN), Some(PDF), PICTURE, Err("content_mismatch")),
        ] {
            let stored = Stored {
                content_type: stored_type,
                ..Stored::new(PNG, bytes)
            };
            let (bucket, requests) = stored.start().await;
            let finding = inspect_for_import(&bucket, "a.png", asked_type).await;
            let found = match finding.unwrap() {
                ImportFinding::Verified(found) => {
                    assert_eq!(found.size, bytes.len() as u64);
                    assert_eq!(found.version, file().version);
                    Ok(found.content_type)
                }
                ImportFinding::Untyped => Err(UNTYPED.to_owned()),
                ImportFinding::Rejected(rejection) => Err(rejection.code),
                ImportFinding::Absent => panic!("{stored_type:?} is there"),
            };
            let expected = expected.map(str::to_owned).map_err(str::to_owned);
            assert_eq!(found, expected, "{stored_type:?} as {asked_type:?}");
            for request in requests.take() {
                assert!(["HEAD", "GET"].contains(&&*request.operation));
            }
        }
    }

    /// Such as the page of a proxy. A rejection would delete the file.
    #[tokio::test]
    async fn repeats_a_check_that_got_another_number_of_bytes() {
        let picture = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let upload = promise_with_checksum("image/png", picture);
        for sent in [
            &b""[..],
            &picture[..8],
            b"<html>",
            b"<html>Please log in</html>",
        ] {
            let stored = Stored {
                sent: Some(sent.into()),
                ..Stored::new("image/png", picture.as_slice())
            };
            let (bucket, _) = stored.start().await;
            let error = inspect(&bucket, &upload, &Semaphore::new(0))
                .await
                .unwrap_err();
            let problem = format!("sent {} of 16 bytes", sent.len());
            assert!(error.to_string().contains(&problem), "{error}");
        }
    }

    #[tokio::test]
    async fn rejects_an_unreadable_upload_only_at_azure_but_every_such_import() {
        for (provider, refusal, is_rejected) in [
            (Provider::Azure, (409, "<Code>BlobArchived</Code>"), true),
            (
                Provider::Aws,
                (403, "<Code>InvalidObjectState</Code>"),
                false,
            ),
        ] {
            let script = move |operation: &str| match operation {
                "HEAD" => (200, "hello"),
                _ => refusal,
            };
            let (mut bucket, _) = scripted_bucket(provider, script).await;
            // Azure's are in base64.
            bucket.config.secret_access_key = Secret::new("a2V5");
            let uploads = [
                promise("text/plain", b"hello"),
                promise_with_checksum("text/plain", b"hello"),
            ];
            for upload in uploads {
                match inspect(&bucket, &upload, &Semaphore::new(1)).await {
                    Ok(Finding::Rejected(rejection)) if is_rejected => {
                        assert_eq!(rejection.code, "unreadable");
                    }
                    Err(StorageError::Unreadable) if !is_rejected => {}
                    result => panic!("{provider:?}: {result:?}"),
                }
            }
            let finding = inspect_for_import(&bucket, "a.txt", Some("text/plain")).await;
            let ImportFinding::Rejected(rejection) = finding.unwrap() else {
                panic!("{provider:?} does not give out the file");
            };
            assert_eq!(rejection.code, "unreadable");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_the_answer_with_the_whole_file_only_briefly() {
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = bucket_config(Provider::Garage, &url_of(&silent));
        let bucket = Bucket::new(config, reqwest::Client::new());
        let upload = promise(PDF, b"%PDF-1.7");
        let stored = StoredFile {
            size: upload.size,
            content_type: None,
            checksum_sha256: None,
            version: file().version,
        };
        let started_at = Instant::now();
        let error = read_whole(&bucket, &upload, &stored).await.unwrap_err();
        assert!(matches!(error, StorageError::Unavailable(_)), "{error}");
        assert_eq!(started_at.elapsed().as_secs(), ANSWER_TIMEOUT.as_secs());
    }
}
