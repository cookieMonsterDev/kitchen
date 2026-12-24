//! Valid records and settings for the unit tests. Tests change the fields they are about.

use std::{collections::BTreeSet, time::Duration};

use axum::Router;
use jiff::Timestamp;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tracing::{
    Dispatch,
    subscriber::{DefaultGuard, NoSubscriber},
};
use tracing_subscriber::util::SubscriberInitExt;

use crate::{
    config::{ApiKey, BucketConfig, Provider, Secret, UploadSettings},
    media::{ImageFormat, OutputFormat},
    model::{File, FileVersion, Metadata, NewUpload, Upload, UploadStatus, new_id},
    recipes::{JobSpec, Recipe, RecipeJob},
    store::{Store, WaitingLimits},
    worker::{LeaseKeeper, Shutdown},
};

pub const LEASE: Duration = Duration::from_secs(30);

/// Hands `subscriber` what this thread logs, until the result is dropped.
///
/// The second subscriber wants nothing, but must exist. If there is only one, `tracing` asks the
/// first thread that reaches a log statement whether somebody wants the message. In another test
/// nobody does, and `tracing` then skips the statement everywhere.
pub fn collect_logs(subscriber: impl SubscriberInitExt) -> (DefaultGuard, Dispatch) {
    let second = Dispatch::new(NoSubscriber::default());
    (subscriber.set_default(), second)
}

/// The URL of a server on this machine.
pub fn url_of(listener: &TcpListener) -> String {
    format!("http://{}", listener.local_addr().unwrap())
}

/// Serves `router` on this machine, and returns its URL.
pub async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url_of(&listener);
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

pub const NO_LIMITS: WaitingLimits = WaitingLimits {
    per_api_key: 1000,
    per_owner: 1000,
};

/// An upload of the API key `web` whose first scheduled check is due.
pub fn new_upload(key: &str) -> NewUpload {
    let now = Timestamp::now();
    NewUpload {
        id: new_id("upl"),
        api_key_id: "web".to_owned(),
        idempotency_key: format!("request-{key}"),
        request_hash: "hash".to_owned(),
        bucket: "photos".to_owned(),
        key: key.to_owned(),
        content_type: "image/png".to_owned(),
        size: 42,
        checksum_sha256: None,
        owner: "ann".to_owned(),
        external_id: None,
        recipe: None,
        metadata: Metadata::new(),
        multipart: None,
        traceparent: None,
        created_at: now,
        expires_at: now + Duration::from_secs(60),
        checks_end_at: now + Duration::from_secs(120),
        first_check_at: now,
    }
}

/// Like [`new_upload`], when its first check is running.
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

/// With jobs of these names, which convert to WebP.
pub fn recipe(name: &str, patterns: &[&str], jobs: &[&str]) -> Recipe {
    let pattern = |pattern: &&str| (*pattern).to_owned().try_into().unwrap();
    let job = |name: &&str| RecipeJob {
        name: (*name).to_owned(),
        spec: JobSpec::Convert {
            format: OutputFormat::Image(ImageFormat::Webp),
        },
    };
    Recipe {
        name: name.to_owned(),
        patterns: patterns.iter().map(pattern).collect(),
        jobs: jobs.iter().map(job).collect(),
    }
}

pub fn file() -> File {
    File {
        size: 42,
        content_type: "image/png".to_owned(),
        checksum_sha256: None,
        version: FileVersion {
            etag: "\"1\"".to_owned(),
            version_id: None,
        },
        media: None,
    }
}

pub fn bucket_config(provider: Provider, endpoint: &str) -> BucketConfig {
    let endpoint: url::Url = endpoint.parse().unwrap();
    BucketConfig {
        provider,
        name: "files".to_owned(),
        region: "us-east-1".to_owned(),
        public_endpoint: endpoint.clone(),
        endpoint,
        access_key_id: "test-access".to_owned(),
        secret_access_key: Secret::new("test-secret"),
        max_file_bytes: 1000,
        content_types: vec![],
        keeps_rejected: false,
        event_token_sha256: None,
    }
}

/// Its secret is `<id>-secret`, and it may use the bucket `photos`.
pub fn api_key(id: &str) -> ApiKey {
    ApiKey {
        id: id.to_owned(),
        secret_sha256: Sha256::digest(format!("{id}-secret")).into(),
        buckets: BTreeSet::from(["photos".to_owned()]),
        key_prefixes: vec![],
        requests_per_second: 1000.try_into().unwrap(),
        max_waiting_uploads: 1000,
        max_waiting_uploads_per_owner: 1000,
    }
}

pub fn upload_settings() -> UploadSettings {
    UploadSettings {
        url_lifetime: Duration::from_secs(60),
        grace_period: Duration::from_secs(60),
        first_check_after: Duration::from_secs(30),
        scheduled_checks_per_second: 10.try_into().unwrap(),
    }
}

pub fn lease_keeper(store: &Store, shutdown: &Shutdown) -> LeaseKeeper {
    LeaseKeeper {
        store: store.clone(),
        duration: LEASE,
        abort: shutdown.abort.clone(),
    }
}
