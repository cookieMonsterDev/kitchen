use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::net::TcpListener;

use super::Bucket;
use crate::{config::Provider, testing::bucket_config};

/// A bucket in memory. Every file has the version of [`crate::testing::file`].
#[derive(Clone, Default)]
pub struct MemoryBucket {
    files: Arc<Mutex<BTreeMap<String, StoredBytes>>>,
    /// Makes it refuse every request.
    pub fails: Arc<AtomicBool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredBytes {
    pub content_type: String,
    pub bytes: Bytes,
}

impl MemoryBucket {
    pub async fn start(&self) -> Bucket {
        let router = Router::new()
            .route("/files/{*key}", get(Self::read).put(Self::write))
            .with_state(self.clone());
        serve(Provider::Garage, router).await
    }

    pub fn put(&self, key: &str, content_type: &str, bytes: impl Into<Bytes>) {
        let file = StoredBytes {
            content_type: content_type.to_owned(),
            bytes: bytes.into(),
        };
        self.files.lock().unwrap().insert(key.to_owned(), file);
    }

    pub fn files(&self) -> BTreeMap<String, StoredBytes> {
        self.files.lock().unwrap().clone()
    }

    async fn read(
        State(bucket): State<Self>,
        Path(key): Path<String>,
        headers: HeaderMap,
    ) -> Response {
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

    async fn write(
        State(bucket): State<Self>,
        Path(key): Path<String>,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> StatusCode {
        if bucket.fails.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        bucket.put(&key, headers["content-type"].to_str().unwrap(), bytes);
        StatusCode::OK
    }
}

async fn serve(provider: Provider, router: Router) -> Bucket {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    Bucket::new(bucket_config(provider, &endpoint), reqwest::Client::new())
}

/// What a [`scripted_bucket`] was asked for.
#[derive(Clone, Default)]
pub struct Requests(Arc<Mutex<Vec<ReceivedRequest>>>);

pub struct ReceivedRequest {
    /// The method, followed by the parameter that makes it about a multipart upload, such as
    /// `POST uploads`, `GET uploadId` or, at Azure, `PUT comp`.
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
    let requests = Requests::default();
    let received = requests.clone();
    let answer = async move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
        let query = uri.query().unwrap_or_default().to_owned();
        let parameter = ["uploads", "uploadId", "comp"]
            .into_iter()
            .find(|name| query.contains(&format!("{name}=")));
        let words: Vec<_> = [method.as_str()].into_iter().chain(parameter).collect();
        let operation = words.join(" ");
        let (status, answer) = script(&operation);
        received.0.lock().unwrap().push(ReceivedRequest {
            operation,
            query,
            headers,
            body,
        });
        let etag = crate::testing::file().version.etag;
        let status = StatusCode::from_u16(status).unwrap();
        (status, [("etag", etag)], answer)
    };
    let bucket = serve(provider, Router::new().fallback(answer)).await;
    (bucket, requests)
}
