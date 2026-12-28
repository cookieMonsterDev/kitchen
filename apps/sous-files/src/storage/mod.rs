//! Access to the buckets clients upload to.

mod azure;
mod listing;
mod parts;
mod s3;
mod signing;
#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, io, path::Path, sync::Arc, time::Duration};

use base64::{Engine, prelude::BASE64_STANDARD};
use bytes::Bytes;
use futures_util::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use jiff::Timestamp;
use reqwest::{
    Body, Method, RequestBuilder, Response, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, RANGE},
};
use serde::Serialize;
use tokio::{
    fs,
    io::AsyncWriteExt,
    sync::Notify,
    time::{sleep, timeout},
};
use tokio_util::io::ReaderStream;

use crate::{
    config::BucketConfig,
    model::{File, FileVersion, Multipart},
};
use azure::Azure;
use listing::{Listing, has_dot_segment};
use s3::S3;

pub use s3::JOIN_TIMEOUT;

const SHA256_HEADER: &str = "x-amz-checksum-sha256";

/// How long the node's own signed requests are valid: as much clock difference as S3
/// tolerates in requests signed by header.
const REQUEST_LIFETIME: Duration = Duration::from_mins(15);

/// Covers the whole answer of every request but those that transfer a whole file. A new
/// upload waits for such an answer.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// Ends the transfer of a whole file when nothing moves for this long. A file that is being
/// stored counts as moved once its last bytes are in the buffers of the connection. This
/// leaves a slow connection the time to send those few megabytes, and the provider the time
/// to answer.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How much of a file that is being stored is read at once. Each read is a task on another
/// thread, so with 64 KiB, storing took up to a third more processor time.
const CHUNK_BYTES: usize = 256 * 1024;

const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

/// Enough for [`MAX_LISTED_KEYS`] of 1024 bytes when all their characters are escaped, and for
/// the list of [`crate::config::MAX_PARTS`] parts, which needs about 300 KB.
const MAX_ANSWER_BYTES: usize = 8 * 1024 * 1024;

/// Most keys that every provider lists at once.
pub const MAX_LISTED_KEYS: usize = 1000;

/// The configured buckets by alias.
pub type Buckets = BTreeMap<String, Arc<Bucket>>;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    /// The file is gone, or its bytes are no longer the ones that were verified.
    #[error("the file changed or was deleted")]
    Changed,
    /// The file is there, but the provider does not give out its bytes. At Azure a client can choose
    /// this for its file.
    #[error("the file is archived, encrypted with another key, being copied, or set to expire")]
    Unreadable,
    /// Any other failure. Trying again later can help, also after a configuration fix.
    #[error("the bucket failed: {0}")]
    Unavailable(String),
    #[error("cannot use a temporary file: {0}")]
    LocalFile(#[from] io::Error),
}

/// What a client must send to store one file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PresignedRequest {
    pub method: &'static str,
    pub url: String,
    /// Headers the client must set exactly like this. Except by Azure, the size is enforced
    /// too, through the `Content-Length` that HTTP clients set themselves.
    pub headers: BTreeMap<&'static str, String>,
}

/// The promise of an upload, which the presigned request enforces as far as the provider
/// can.
#[derive(Clone, Copy, Debug)]
pub struct PutConditions<'a> {
    pub content_type: &'a str,
    pub size: u64,
    /// Base64.
    pub checksum_sha256: Option<&'a str>,
}

/// What the provider answers instead of the headers that are stored with a file. `None` keeps
/// them.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResponseOverrides<'a> {
    pub cache_control: Option<&'a str>,
    pub content_disposition: Option<&'a str>,
    pub content_type: Option<&'a str>,
}

/// What the provider reports about a stored file.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredFile {
    pub size: u64,
    pub content_type: Option<String>,
    /// Base64, when the provider has verified and kept it.
    pub checksum_sha256: Option<String>,
    pub version: FileVersion,
}

/// What the provider still has of a multipart upload after [`Bucket::join_parts`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Parts {
    /// Some are missing, or the provider cannot join them, for example because another file has
    /// the key.
    Kept,
    /// They were joined or deleted.
    Gone,
}

/// Some of the keys that [`Bucket::list`] found.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyPage {
    /// Can be empty although more follow.
    pub keys: Vec<String>,
    /// The number of files that were left out, because no request can name their keys.
    pub unusable: usize,
    /// Where the next page starts. `None` after the last one.
    pub next: Option<String>,
}

pub struct Bucket {
    pub config: BucketConfig,
    http: reqwest::Client,
}

/// What differs between the providers.
enum Adapter<'a> {
    S3(S3<'a>),
    Azure(Azure<'a>),
}

impl Bucket {
    pub fn new(config: BucketConfig, http: reqwest::Client) -> Self {
        Self { config, http }
    }

    fn adapter(&self) -> Adapter<'_> {
        let (config, http) = (&self.config, &self.http);
        match s3::Protocol::of(config.provider) {
            Some(protocol) => Adapter::S3(S3 {
                config,
                protocol,
                http,
            }),
            None => Adapter::Azure(Azure { config, http }),
        }
    }

    /// The same arguments always give the same URL, so repeating a request returns it
    /// again.
    pub fn presign_put(
        &self,
        key: &str,
        conditions: PutConditions<'_>,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> PresignedRequest {
        match self.adapter() {
            Adapter::S3(s3) => s3.presign_put(key, conditions, signed_at, lifetime),
            Adapter::Azure(azure) => azure.presign_put(key, conditions, signed_at, lifetime),
        }
    }

    /// A URL to download the file at the key with a `GET`. With the ID of a version, it never
    /// gives other bytes.
    pub fn presign_get(
        &self,
        key: &str,
        version: Option<&FileVersion>,
        overrides: ResponseOverrides<'_>,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> String {
        match self.adapter() {
            Adapter::S3(s3) => s3.presign_get(key, version, overrides, signed_at, lifetime),
            Adapter::Azure(azure) => {
                azure.presign_get(key, version, overrides, signed_at + lifetime)
            }
        }
    }

    /// Whether the bucket has a file at the key. At S3 this takes one request where
    /// [`Bucket::stat`] can take two, but a missing bucket looks like a free key.
    pub async fn is_taken(&self, key: &str) -> Result<bool, StorageError> {
        match self.adapter() {
            Adapter::S3(s3) => s3.is_taken(key).await,
            Adapter::Azure(azure) => match azure.stat(key).await {
                Err(StorageError::Unreadable) => Ok(true),
                stored => Ok(stored?.is_some()),
            },
        }
    }

    /// Returns `None` only when the provider says that the key does not exist.
    pub async fn stat(&self, key: &str) -> Result<Option<StoredFile>, StorageError> {
        match self.adapter() {
            Adapter::S3(s3) => s3.stat(key).await,
            Adapter::Azure(azure) => azure.stat(key).await,
        }
    }

    /// Streams this exact version, at most its first `limit` bytes when given.
    pub async fn read(
        &self,
        key: &str,
        version: &FileVersion,
        limit: Option<u64>,
    ) -> Result<BoxStream<'static, Result<Bytes, StorageError>>, StorageError> {
        let mut request = match self.adapter() {
            Adapter::S3(s3) => s3.read_request(key, version),
            Adapter::Azure(azure) => azure.read_request(key, version),
        };
        if let Some(limit) = limit {
            let range = format!("bytes=0-{}", limit.saturating_sub(1));
            request = request.header(RANGE, range).timeout(ANSWER_TIMEOUT);
        }
        let response = timeout(STALL_TIMEOUT, request.send())
            .await
            .map_err(|_| stalled())?
            .map_err(connection_error)?;
        match response.status() {
            StatusCode::PRECONDITION_FAILED => return Err(StorageError::Changed),
            // An empty file has no first byte.
            StatusCode::RANGE_NOT_SATISFIABLE => return Ok(stream::empty().boxed()),
            status if !status.is_success() => {
                let refusal = Refusal::read(response).await;
                return Err(if refusal.is_missing_file() {
                    StorageError::Changed
                } else {
                    refusal.into()
                });
            }
            _ => {}
        }
        if let Some(limit) = limit
            && response.content_length().is_none_or(|size| size > limit)
        {
            return Err(StorageError::Unavailable("it ignored the range".to_owned()));
        }
        let chunks = response.bytes_stream().map_err(connection_error);
        Ok(end_when_stalled(chunks.boxed()))
    }

    /// Saves this exact file at `path`.
    pub async fn download(&self, key: &str, file: &File, path: &Path) -> Result<(), StorageError> {
        let mut chunks = self.read(key, &file.version, None).await?;
        let mut target = fs::File::create(path).await?;
        let mut received = 0;
        while let Some(chunk) = chunks.try_next().await? {
            received += chunk.len() as u64;
            if received > file.size {
                break;
            }
            target.write_all(&chunk).await?;
        }
        target.flush().await?;
        if received != file.size {
            let problem = format!("it sent {received} of {} bytes", file.size);
            return Err(StorageError::Unavailable(problem));
        }
        Ok(())
    }

    /// Stores a file, in place of the current one if there is one, and returns its size.
    pub async fn store(
        &self,
        key: &str,
        content_type: &str,
        file: fs::File,
    ) -> Result<u64, StorageError> {
        let size = file.metadata().await?.len();
        let request = match self.adapter() {
            Adapter::S3(s3) => s3.request(Method::PUT, key, &[]),
            Adapter::Azure(azure) => azure.store_request(key),
        };
        // The connection asks for a chunk when it has room for it.
        let progress = Arc::new(Notify::new());
        let chunks = ReaderStream::with_capacity(file, CHUNK_BYTES).inspect({
            let progress = Arc::clone(&progress);
            move |_| progress.notify_one()
        });
        let answer = request
            .header(CONTENT_TYPE, content_type)
            .header(CONTENT_LENGTH, size)
            .body(Body::wrap_stream(chunks))
            .send();
        let response = while_moving(answer, &progress)
            .await?
            .map_err(connection_error)?;
        if response.status().is_success() {
            Ok(size)
        } else {
            Err(Refusal::read(response).await.into())
        }
    }

    /// Deletes the current file. Succeeds when there is none.
    pub async fn delete(&self, key: &str) -> Result<(), StorageError> {
        send_deletion(match self.adapter() {
            Adapter::S3(s3) => s3.request(Method::DELETE, key, &[]),
            Adapter::Azure(azure) => azure.delete_request(key),
        })
        .await
    }

    /// Lists files whose keys start with `prefix`, up to `limit` of them, which is at most
    /// [`MAX_LISTED_KEYS`]. `page` is [`KeyPage::next`] of the page before.
    ///
    /// Any doubt about the answer is an error, so an empty last page means that there are none.
    pub async fn list(
        &self,
        prefix: &str,
        page: Option<&str>,
        limit: usize,
    ) -> Result<KeyPage, StorageError> {
        let (request, parse): (_, fn(&str) -> Option<Listing>) = match self.adapter() {
            Adapter::S3(s3) => (s3.list_request(prefix, page, limit), s3::listed_keys),
            Adapter::Azure(azure) => (azure.list_request(prefix, page, limit), azure::listed_blobs),
        };
        let response = send(request).await?;
        if !response.status().is_success() {
            return Err(Refusal::read(response).await.into());
        }
        let unexpected = || {
            let problem = "it gave an unexpected answer to the listing of files";
            StorageError::Unavailable(problem.to_owned())
        };
        let answer = read_answer(response).await?;
        let Listing { mut keys, next } = parse(&answer).ok_or_else(unexpected)?;
        // The caller may delete all of them, and goes on until the last page. So a provider that
        // ignored the prefix or the page must not pass.
        let has_others = keys.iter().any(|key| !key.starts_with(prefix));
        let is_repeated = page.is_some() && next.as_deref() == page;
        if has_others || is_repeated {
            return Err(unexpected());
        }
        // Neither clients nor jobs can store files with these keys, only somebody else who has
        // credentials for the bucket. An error would stop the caller forever because of them.
        let count = keys.len();
        keys.retain(|key| !has_dot_segment(key));
        let unusable = count - keys.len();
        Ok(KeyPage {
            keys,
            unusable,
            next,
        })
    }

    pub async fn start_multipart(
        &self,
        key: &str,
        content_type: &str,
        size: u64,
    ) -> Result<Multipart, StorageError> {
        match self.adapter() {
            Adapter::S3(s3) => s3.start_multipart(key, content_type, size).await,
            Adapter::Azure(_) => Ok(azure::start_multipart(content_type, size)),
        }
    }

    /// What the client must send to store each part, in the order of the parts. The same
    /// arguments always give the same URLs, like those of [`Bucket::presign_put`].
    pub fn presign_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> Vec<PresignedRequest> {
        match self.adapter() {
            Adapter::S3(s3) => s3.presign_parts(key, multipart, size, signed_at, lifetime),
            Adapter::Azure(azure) => azure.presign_parts(key, multipart, size, signed_at, lifetime),
        }
    }

    /// Joins the parts to the file if all are there.
    ///
    /// Repeating it is safe: it does nothing once the parts are joined, or gone.
    pub async fn join_parts(
        &self,
        key: &str,
        multipart: &Multipart,
        size: u64,
    ) -> Result<Parts, StorageError> {
        match self.adapter() {
            Adapter::S3(s3) => s3.join_parts(key, multipart, size).await,
            Adapter::Azure(azure) => azure.join_parts(key, multipart, size).await,
        }
    }

    /// Deletes the parts, and refuses further ones. Succeeds when there is nothing to abort.
    ///
    /// Azure has no such request. It deletes the parts itself after a week, and the URLs of
    /// the parts work until they expire.
    pub async fn abort_multipart(
        &self,
        key: &str,
        multipart: &Multipart,
    ) -> Result<(), StorageError> {
        match self.adapter() {
            Adapter::S3(s3) => s3.abort_multipart(key, multipart).await,
            Adapter::Azure(_) => Ok(()),
        }
    }
}

/// Succeeds when there is nothing to delete.
async fn send_deletion(request: RequestBuilder) -> Result<(), StorageError> {
    let response = send(request).await?;
    if response.status().is_success() {
        return Ok(());
    }
    let refusal = Refusal::read(response).await;
    if refusal.is_missing_file() || refusal.is_missing_multipart() {
        Ok(())
    } else {
        Err(refusal.into())
    }
}

/// `version_id_header` is the response header that reports the version ID, if there is one.
fn stored_file(
    headers: &HeaderMap,
    version_id_header: Option<&str>,
) -> Result<StoredFile, StorageError> {
    let text = |name: &str| Some(headers.get(name)?.to_str().ok()?.to_owned());
    let missing = |name| StorageError::Unavailable(format!("it did not report the {name}"));
    Ok(StoredFile {
        size: text("content-length")
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| missing("size"))?,
        // A client chooses it at Azure. One that is not ASCII must not count as unreported.
        content_type: headers
            .get("content-type")
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
        // That of a multipart upload has the form `<base64>-<parts>`. It is not the
        // checksum of the file.
        checksum_sha256: text(SHA256_HEADER).filter(|checksum| is_sha256(checksum)),
        version: FileVersion {
            etag: text("etag").ok_or_else(|| missing("ETag"))?,
            // A file stored without versioning has the ID `null`, and so does the next
            // one that replaces it.
            version_id: version_id_header.and_then(text).filter(|id| id != "null"),
        },
    })
}

/// Whether the text is a SHA-256 in base64.
pub fn is_sha256(checksum: &str) -> bool {
    BASE64_STANDARD
        .decode(checksum)
        .is_ok_and(|digest| digest.len() == 32)
}

/// An answer other than success.
struct Refusal {
    status: StatusCode,
    /// The provider's error code, such as `NoSuchKey`.
    code: Option<String>,
}

impl Refusal {
    async fn read(mut response: Response) -> Self {
        // Azure sends the code in a header too, which the answer to HEAD needs.
        let header = response.headers().get("x-ms-error-code");
        let header_code = header.and_then(|code| plain_code(code.to_str().ok()?));
        let mut body = Vec::new();
        let read = async {
            while body.len() < MAX_ERROR_BODY_BYTES
                && let Ok(Some(chunk)) = response.chunk().await
            {
                body.extend_from_slice(&chunk);
            }
        };
        // The status alone says enough when the rest does not come.
        let _ = timeout(ANSWER_TIMEOUT, read).await;
        Self {
            status: response.status(),
            code: header_code.or_else(|| error_code(&String::from_utf8_lossy(&body))),
        }
    }

    /// Whether the key or version does not exist. A 404 for another reason, such as a wrong
    /// bucket name or endpoint, says nothing about the file.
    fn is_missing_file(&self) -> bool {
        self.status == StatusCode::NOT_FOUND
            && matches!(
                self.code.as_deref(),
                Some("NoSuchKey" | "NoSuchVersion" | "BlobNotFound")
            )
    }

    /// Whether the file is stored in a way in which it cannot be read. The last code is that of S3
    /// for an archived file, whose properties it still reports.
    fn is_unreadable_file(&self) -> bool {
        matches!(
            self.code.as_deref(),
            Some(
                "BlobArchived"
                    | "BlobBeingRehydrated"
                    | "BlobUsesCustomerSpecifiedEncryption"
                    | "OperationNotAllowedOnIncrementalCopyBlob"
                    | "PendingCopyOperation"
                    | "InvalidObjectState"
            )
        )
    }

    /// Whether the parts were joined or aborted.
    fn is_missing_multipart(&self) -> bool {
        self.code.as_deref() == Some("NoSuchUpload")
    }
}

impl From<Refusal> for StorageError {
    fn from(refusal: Refusal) -> Self {
        if refusal.is_unreadable_file() {
            return Self::Unreadable;
        }
        let code = refusal.code.as_deref().unwrap_or("no error code");
        Self::Unavailable(format!("it answered {} ({code})", refusal.status))
    }
}

/// Reads nothing else from the answer, because the rest can quote the signature.
fn error_code(body: &str) -> Option<String> {
    plain_code(element(body, "Code")?)
}

fn plain_code(code: &str) -> Option<String> {
    let is_plain = code.len() <= 64 && code.bytes().all(|byte| byte.is_ascii_alphanumeric());
    is_plain.then(|| code.to_owned())
}

/// The text of the first XML element with this name, which has no attributes.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    let (text, _) = rest.split_once(&format!("</{name}>"))?;
    Some(text)
}

/// Reads a whole answer in XML.
async fn read_answer(mut response: Response) -> Result<String, StorageError> {
    let mut answer = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(connection_error)? {
        answer.extend_from_slice(&chunk);
        if answer.len() > MAX_ANSWER_BYTES {
            let problem = "its answer is too long".to_owned();
            return Err(StorageError::Unavailable(problem));
        }
    }
    Ok(String::from_utf8_lossy(&answer).into_owned())
}

async fn send(request: RequestBuilder) -> Result<Response, StorageError> {
    let answer = request.timeout(ANSWER_TIMEOUT).send().await;
    answer.map_err(connection_error)
}

/// Waits for the end of a transfer that reports its progress.
async fn while_moving<T>(
    transfer: impl Future<Output = T>,
    progress: &Notify,
) -> Result<T, StorageError> {
    tokio::pin!(transfer);
    loop {
        tokio::select! {
            result = &mut transfer => return Ok(result),
            () = progress.notified() => {}
            () = sleep(STALL_TIMEOUT) => return Err(stalled()),
        }
    }
}

fn end_when_stalled(
    chunks: BoxStream<'static, Result<Bytes, StorageError>>,
) -> BoxStream<'static, Result<Bytes, StorageError>> {
    stream::try_unfold(chunks, async |mut chunks| {
        let next = timeout(STALL_TIMEOUT, chunks.try_next()).await;
        let chunk = next.map_err(|_| stalled())??;
        Ok(chunk.map(|chunk| (chunk, chunks)))
    })
    .boxed()
}

fn stalled() -> StorageError {
    StorageError::Unavailable("the transfer stalled".to_owned())
}

fn connection_error(error: reqwest::Error) -> StorageError {
    StorageError::Unavailable(kitchen_http::describe(error))
}
