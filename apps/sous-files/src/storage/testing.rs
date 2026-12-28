use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::time::sleep;
use url::form_urlencoded;

use super::Bucket;
use crate::{
    config::Provider,
    testing::{bucket_config, serve},
};

/// A bucket in memory. Every file has the version of [`crate::testing::file`].
#[derive(Clone, Default)]
pub struct MemoryBucket {
    files: Arc<Mutex<BTreeMap<String, StoredBytes>>>,
    /// The keys of stored files, in the order in which they were stored.
    order: Arc<Mutex<Vec<String>>>,
    /// Pairs of files by the ends of their keys. The first one is stored only after the second.
    pub waits: Arc<Mutex<Vec<[&'static str; 2]>>>,
    /// Makes it refuse every request.
    pub fails: Arc<AtomicBool>,
    /// Makes it answer no request to read a file until this ends.
    pub hangs: Arc<AtomicBool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredBytes {
    pub content_type: String,
    pub bytes: Bytes,
}

impl MemoryBucket {
    pub async fn start(&self) -> Bucket {
        let router = Router::new()
            .route("/files", get(Self::list))
            .route(
                "/files/{*key}",
                get(Self::read).put(Self::write).delete(Self::delete),
            )
            .with_state(self.clone());
        bucket_at(Provider::Garage, router).await
    }

    pub fn put(&self, key: &str, content_type: &str, bytes: impl Into<Bytes>) {
        let file = StoredBytes {
            content_type: content_type.to_owned(),
            bytes: bytes.into(),
        };
        self.files.lock().unwrap().insert(key.to_owned(), file);
        self.order.lock().unwrap().push(key.to_owned());
    }

    pub fn order(&self) -> Vec<String> {
        self.order.lock().unwrap().clone()
    }

    /// Whether a file has to wait for one that is not stored yet.
    fn must_wait(&self, key: &str) -> bool {
        let order = self.order();
        let is_stored = |end: &str| order.iter().any(|stored| stored.ends_with(end));
        let waits = self.waits.lock().unwrap();
        waits
            .iter()
            .any(|[first, second]| key.ends_with(first) && !is_stored(second))
    }

    pub fn files(&self) -> BTreeMap<String, StoredBytes> {
        self.files.lock().unwrap().clone()
    }

    async fn read(
        State(bucket): State<Self>,
        Path(key): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        while bucket.hangs.load(Ordering::Relaxed) {
            sleep(Duration::from_millis(5)).await;
        }
        if bucket.fails.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        match bucket.files().remove(&key) {
            Some(StoredBytes {
                content_type,
                mut bytes,
            }) => {
                // Only the start of a file is ever asked for.
                if let Some(range) = headers.get("range") {
                    let last = range.to_str().unwrap().strip_prefix("bytes=0-").unwrap();
                    bytes.truncate(last.parse::<usize>().unwrap() + 1);
                }
                let etag = crate::testing::file().version.etag;
                ([("content-type", content_type), ("etag", etag)], bytes).into_response()
            }
            None => (StatusCode::NOT_FOUND, "<Code>NoSuchKey</Code>").into_response(),
        }
    }

    /// The keys must need no escapes. The last one of a page is the token for the next.
    async fn list(State(bucket): State<Self>, uri: Uri) -> Response {
        if bucket.fails.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let query = uri.query().unwrap_or_default().as_bytes();
        let query: HashMap<_, _> = form_urlencoded::parse(query).collect();
        let limit = query["max-keys"].parse().unwrap();
        let keys = bucket.files().into_keys().filter(|key| {
            let last = query.get("continuation-token");
            key.starts_with(&*query["prefix"]) && last.is_none_or(|last| **key > **last)
        });
        let mut keys: Vec<_> = keys.take(limit + 1).collect();
        let is_truncated = keys.len() > limit;
        keys.truncate(limit);
        let next = keys
            .last()
            .filter(|_| is_truncated)
            .map(|last| format!("<NextContinuationToken>{last}</NextContinuationToken>"));
        let next = next.unwrap_or_default();
        let files: String = keys
            .iter()
            .map(|key| format!("<Contents><Key>{key}</Key></Contents>"))
            .collect();
        format!(
            "<ListBucketResult><IsTruncated>{is_truncated}</IsTruncated>{next}{files}\
             </ListBucketResult>"
        )
        .into_response()
    }

    async fn delete(State(bucket): State<Self>, Path(key): Path<String>) -> StatusCode {
        if bucket.fails.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        bucket.files.lock().unwrap().remove(&key);
        StatusCode::NO_CONTENT
    }

    async fn write(
        State(bucket): State<Self>,
        Path(key): Path<String>,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> StatusCode {
        if bucket.fails.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        while bucket.must_wait(&key) {
            sleep(Duration::from_millis(5)).await;
        }
        bucket.put(&key, headers["content-type"].to_str().unwrap(), bytes);
        StatusCode::OK
    }
}

async fn bucket_at(provider: Provider, router: Router) -> Bucket {
    let endpoint = serve(router).await;
    Bucket::new(bucket_config(provider, &endpoint), reqwest::Client::new())
}

/// What a [`scripted_bucket`] was asked for.
#[derive(Clone, Default)]
pub struct Requests(Arc<Mutex<Vec<ReceivedRequest>>>);

pub struct ReceivedRequest {
    /// The method, followed by the parameter that makes it about a multipart upload or a list,
    /// such as `POST uploads`, `GET uploadId`, `GET list-type` or, at Azure, `PUT comp`.
    pub operation: String,
    pub query: String,
    pub headers: HeaderMap,
    pub body: String,
}

impl Requests {
    /// Returns the requests since the last call.
    pub fn take(&self) -> Vec<ReceivedRequest> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    /// Like [`Self::take`], but only the operations.
    pub fn take_operations(&self) -> Vec<String> {
        let requests = self.take().into_iter();
        requests.map(|request| request.operation).collect()
    }
}

/// A bucket whose provider answers each operation with a status and a body from `script`.
pub async fn scripted_bucket(
    provider: Provider,
    script: impl Fn(&str) -> (u16, &'static str) + Clone + Send + Sync + 'static,
) -> (Bucket, Requests) {
    let answer = move |request: &ReceivedRequest| {
        let (status, body) = script(&request.operation);
        let etag = crate::testing::file().version.etag;
        let status = StatusCode::from_u16(status).unwrap();
        (status, [("etag", etag)], body).into_response()
    };
    answering_bucket(provider, answer).await
}

/// A bucket whose provider answers each request with what `answer` makes of it.
pub async fn answering_bucket(
    provider: Provider,
    answer: impl Fn(&ReceivedRequest) -> Response + Clone + Send + Sync + 'static,
) -> (Bucket, Requests) {
    let requests = Requests::default();
    let received = requests.clone();
    let handle = async move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
        let query = uri.query().unwrap_or_default().to_owned();
        let parameter = ["uploads", "uploadId", "comp", "list-type"]
            .into_iter()
            .find(|name| query.contains(&format!("{name}=")));
        let words: Vec<_> = [method.as_str()].into_iter().chain(parameter).collect();
        let operation = words.join(" ");
        let request = ReceivedRequest {
            operation,
            query,
            headers,
            body,
        };
        let response = answer(&request);
        received.0.lock().unwrap().push(request);
        response
    };
    let bucket = bucket_at(provider, Router::new().fallback(handle)).await;
    (bucket, requests)
}
