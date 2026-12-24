//! Access to the buckets clients upload to.

mod multipart;
mod protocol;
mod signer;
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
use reqwest::{Body, Method, RequestBuilder, Response, StatusCode, header::HeaderMap};
use serde::Serialize;
use tokio::{
    fs,
    io::AsyncWriteExt,
    sync::Notify,
    time::{sleep, timeout},
};
use tokio_util::io::ReaderStream;

use crate::{
    config::{BucketConfig, Provider},
    model::{File, FileVersion},
};
use protocol::Protocol;
use signer::Signer;

const SHA256_HEADER: &str = "x-amz-checksum-sha256";

/// How long the server's own signed requests are valid: as much clock difference as S3
/// tolerates in requests signed by header.
const REQUEST_LIFETIME: Duration = Duration::from_mins(15);

/// Covers the whole answer of every request but those that transfer a whole file. A new
/// upload waits for such an answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// Ends the transfer of a whole file when nothing moves for this long. A file that is being
/// stored counts as moved once its last bytes are in the buffers of the connection. This
/// leaves a slow connection the time to send those few megabytes, and the provider the time
/// to answer.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

const CHUNK_BYTES: usize = 64 * 1024;

const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

/// The configured buckets by alias.
pub type Buckets = BTreeMap<String, Arc<Bucket>>;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    /// The file is gone, or its bytes are no longer the ones that were verified.
    #[error("the file changed or was deleted")]
    Changed,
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
    /// Headers the client must set exactly like this. The size is enforced too, through the
    /// `Content-Length` that HTTP clients set themselves.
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
    /// Some are missing, or another file has the key.
    Kept,
    /// They were joined or deleted.
    Gone,
}

pub struct Bucket {
    pub config: BucketConfig,
    protocol: Protocol,
    http: reqwest::Client,
}

impl Bucket {
    pub fn new(config: BucketConfig, http: reqwest::Client) -> Self {
        Self {
            protocol: Protocol::of(config.provider),
            config,
            http,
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
        let PutConditions {
            content_type,
            size,
            checksum_sha256,
        } = conditions;
        let mut headers = BTreeMap::from([("content-type", content_type.to_owned())]);
        if let Some((name, value)) = self.protocol.create_only {
            headers.insert(name, value.to_owned());
        }
        if let Some(checksum) = checksum_sha256
            && self.protocol.has_sha256
        {
            headers.insert(SHA256_HEADER, checksum.to_owned());
        }
        self.presign_bytes(key, &[], headers, size, signed_at, lifetime)
    }

    /// Presigns a `PUT` of exactly `size` bytes.
    fn presign_bytes(
        &self,
        key: &str,
        query: &[(&str, &str)],
        mut headers: BTreeMap<&'static str, String>,
        size: u64,
        signed_at: Timestamp,
        lifetime: Duration,
    ) -> PresignedRequest {
        if self.is_google() {
            // Google documents this limit, but not the effect of a signed Content-Length.
            headers.insert("x-goog-content-length-range", format!("{size},{size}"));
        } else {
            headers.insert("content-length", size.to_string());
        }
        let url = self.signer().presign(
            &signer::Request {
                method: "PUT",
                endpoint: &self.config.public_endpoint,
                path: &self.path(key),
                query,
                headers: &headers,
            },
            signed_at,
            lifetime,
        );
        headers.remove("content-length");
        PresignedRequest {
            method: "PUT",
            url,
            headers,
        }
    }

    /// Whether the bucket has a file at the key. This takes one request where
    /// [`Bucket::stat`] can take two, but a missing bucket looks like a free key.
    pub async fn is_taken(&self, key: &str) -> Result<bool, StorageError> {
        let answer = self.send(Method::HEAD, key, &[], Vec::new());
        let response = answer.await?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(false),
            status if status.is_success() => Ok(true),
            _ => Err(Refusal::read(response).await.into()),
        }
    }

    /// Returns `None` only when the provider says that the key does not exist.
    pub async fn stat(&self, key: &str) -> Result<Option<StoredFile>, StorageError> {
        let mut headers = self.stored_bytes_headers();
        if self.protocol.has_sha256 {
            headers.push(("x-amz-checksum-mode", "ENABLED".to_owned()));
        }
        let answer = self.send(Method::HEAD, key, &[], headers);
        let response = answer.await?;
        let status = response.status();
        if status.is_success() {
            return self.stored_file(response.headers()).map(Some);
        }
        if !status.is_client_error() {
            return Err(Refusal::read(response).await.into());
        }

        // The answer to HEAD has no body, so a missing key looks like a missing bucket, and
        // a wrong secret like a missing permission. The answer to GET names the reason.
        let headers = vec![("range", "bytes=0-0".to_owned())];
        let answer = self.send(Method::GET, key, &[], headers);
        let response = answer.await?;
        if response.status().is_success() {
            let problem = format!("it answered HEAD with {status}, but GET succeeded");
            return Err(StorageError::Unavailable(problem));
        }
        let refusal = Refusal::read(response).await;
        if refusal.is_missing_file() {
            Ok(None)
        } else {
            Err(refusal.into())
        }
    }

    /// Streams this exact version, at most its first `limit` bytes when given.
    pub async fn read(
        &self,
        key: &str,
        version: &FileVersion,
        limit: Option<u64>,
    ) -> Result<BoxStream<'static, Result<Bytes, StorageError>>, StorageError> {
        let mut headers = self.stored_bytes_headers();
        let mut query = Vec::new();
        match (&self.protocol.version_id, &version.version_id) {
            (Some(names), Some(id)) => query.push((names.parameter, id.as_str())),
            _ => headers.push(("if-match", version.etag.clone())),
        }
        if let Some(limit) = limit {
            headers.push(("range", format!("bytes=0-{}", limit.saturating_sub(1))));
        }

        let mut request = self.request(Method::GET, key, &query, headers);
        if limit.is_some() {
            request = request.timeout(ANSWER_TIMEOUT);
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
        let headers = vec![
            ("content-type", content_type.to_owned()),
            ("content-length", size.to_string()),
        ];
        // The connection asks for a chunk when it has room for it.
        let progress = Arc::new(Notify::new());
        let chunks = ReaderStream::with_capacity(file, CHUNK_BYTES).inspect({
            let progress = Arc::clone(&progress);
            move |_| progress.notify_one()
        });
        let answer = self
            .request(Method::PUT, key, &[], headers)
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
        self.delete_at(key, &[]).await
    }

    async fn delete_at(&self, key: &str, query: &[(&str, &str)]) -> Result<(), StorageError> {
        let response = self.send(Method::DELETE, key, query, Vec::new()).await?;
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

    async fn send(
        &self,
        method: Method,
        key: &str,
        query: &[(&str, &str)],
        headers: Vec<(&'static str, String)>,
    ) -> Result<Response, StorageError> {
        let request = self.request(method, key, query, headers);
        let answer = request.timeout(ANSWER_TIMEOUT).send().await;
        answer.map_err(connection_error)
    }

    fn request(
        &self,
        method: Method,
        key: &str,
        query: &[(&str, &str)],
        headers: Vec<(&'static str, String)>,
    ) -> RequestBuilder {
        // The scheme requires a signature only for the provider's own headers. A proxy, such
        // as Google's, may change others on the way.
        let signed_headers = headers
            .iter()
            .filter(|(name, _)| name.starts_with("x-"))
            .cloned()
            .collect();
        let signed = signer::Request {
            method: method.as_str(),
            endpoint: &self.config.endpoint,
            path: &self.path(key),
            query,
            headers: &signed_headers,
        };
        let time = Timestamp::now();
        // Google accepts a presigned `POST` only for uploads of its own kind.
        let (url, signature) = if self.is_google() && method == Method::POST {
            let (url, signature) = self.signer().sign(&signed, time);
            (url, signature.to_vec())
        } else {
            let url = self.signer().presign(&signed, time, REQUEST_LIFETIME);
            (url, Vec::new())
        };
        let mut request = self.http.request(method, url);
        for (name, value) in headers.into_iter().chain(signature) {
            request = request.header(name, value);
        }
        request
    }

    fn signer(&self) -> Signer<'_> {
        Signer {
            dialect: self.protocol.dialect,
            region: &self.config.region,
            access_key_id: &self.config.access_key_id,
            secret_access_key: self.config.secret_access_key.expose(),
        }
    }

    /// The bucket is part of the path, because not every self-hosted provider has a host
    /// name for each bucket.
    fn path(&self, key: &str) -> String {
        format!("/{}/{key}", self.config.name)
    }

    fn is_google(&self) -> bool {
        self.config.provider == Provider::Gcs
    }

    /// Google decompresses files stored with `Content-Encoding: gzip`, and then leaves out
    /// their size, unless the reader accepts gzip.
    fn stored_bytes_headers(&self) -> Vec<(&'static str, String)> {
        if self.is_google() {
            vec![("accept-encoding", "gzip".to_owned())]
        } else {
            Vec::new()
        }
    }

    fn stored_file(&self, headers: &HeaderMap) -> Result<StoredFile, StorageError> {
        let text = |name: &str| Some(headers.get(name)?.to_str().ok()?.to_owned());
        let missing = |name| StorageError::Unavailable(format!("it did not report the {name}"));
        let names = self.protocol.version_id.as_ref();
        Ok(StoredFile {
            size: text("content-length")
                .and_then(|size| size.parse().ok())
                .ok_or_else(|| missing("size"))?,
            content_type: text("content-type"),
            // That of a multipart upload has the form `<base64>-<parts>`. It is not the
            // checksum of the file.
            checksum_sha256: text(SHA256_HEADER).filter(|checksum| is_sha256(checksum)),
            version: FileVersion {
                etag: text("etag").ok_or_else(|| missing("ETag"))?,
                // A file stored without versioning has the ID `null`, and so does the next
                // one that replaces it.
                version_id: names
                    .and_then(|names| text(names.header))
                    .filter(|id| id != "null"),
            },
        })
    }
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
            code: error_code(&String::from_utf8_lossy(&body)),
        }
    }

    /// Whether the key or version does not exist. A 404 for another reason, such as a wrong
    /// bucket name or endpoint, says nothing about the file.
    fn is_missing_file(&self) -> bool {
        self.status == StatusCode::NOT_FOUND
            && matches!(self.code.as_deref(), Some("NoSuchKey" | "NoSuchVersion"))
    }

    /// Whether the parts were joined or aborted.
    fn is_missing_multipart(&self) -> bool {
        self.code.as_deref() == Some("NoSuchUpload")
    }
}

impl From<Refusal> for StorageError {
    fn from(Refusal { status, code }: Refusal) -> Self {
        let code = code.unwrap_or("no error code".to_owned());
        Self::Unavailable(format!("it answered {status} ({code})"))
    }
}

/// Reads nothing else from the answer, because the rest can quote the signature.
fn error_code(body: &str) -> Option<String> {
    let code = element(body, "Code")?;
    let is_plain = code.len() <= 64 && code.bytes().all(|byte| byte.is_ascii_alphanumeric());
    is_plain.then(|| code.to_owned())
}

/// The text of the first XML element with this name, which has no attributes.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    let (text, _) = rest.split_once(&format!("</{name}>"))?;
    Some(text)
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

/// Leaves out the URL, which contains a signature.
fn connection_error(error: reqwest::Error) -> StorageError {
    let error = anyhow::Error::new(error.without_url());
    StorageError::Unavailable(format!("{error:#}"))
}
