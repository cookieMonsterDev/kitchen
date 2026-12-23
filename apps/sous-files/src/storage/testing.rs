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
    http::{HeaderMap, StatusCode},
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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let config = bucket_config(Provider::Garage, &endpoint);
        Bucket::new(config, reqwest::Client::new())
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

    async fn read(State(bucket): State<Self>, Path(key): Path<String>) -> Response {
        if bucket.fails.load(Ordering::Relaxed) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        match bucket.files().remove(&key) {
            Some(StoredBytes {
                content_type,
                bytes,
            }) => {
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
