//! Valid records and settings for the unit tests. Tests change the fields they are about.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use jiff::Timestamp;
use kitchen_config::Secret;
use sha2::{Digest, Sha256};

use crate::{
    config::{ApiKey, BucketConfig, Provider, UploadSettings},
    media::{ImageFormat, OutputFormat},
    model::{File, FileVersion, Metadata, NewUpload, Upload, new_id},
    recipes::{JobSpec, Recipe, RecipeJob},
    store::{Store, WaitingLimits},
    worker::{LeaseKeeper, Shutdown},
};

pub use kitchen_telemetry::testing::{serve, url_of};

pub const LEASE: Duration = Duration::from_secs(30);

pub const NO_LIMITS: WaitingLimits = WaitingLimits {
    per_api_key: 1000,
    per_owner: 1000,
};

/// An upload of the API key `web` whose first scheduled check is due. Its times are in whole seconds,
/// like those of the API.
pub fn new_upload(key: &str) -> NewUpload {
    let now = Timestamp::from_second(Timestamp::now().as_second()).unwrap();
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
    Upload {
        checksum_sha256: Some("promised".to_owned()),
        tries: 1,
        ..new_upload("a.png").into()
    }
}

/// With jobs of these names, which convert to WebP.
pub fn recipe(name: &str, patterns: &[&str], jobs: &[&str]) -> Recipe {
    let pattern = |pattern: &&str| (*pattern).to_owned().try_into().unwrap();
    let job = |name: &&str| RecipeJob {
        name: (*name).to_owned(),
        spec: JobSpec::Convert {
            format: OutputFormat::Image(ImageFormat::Webp),
            quality: None,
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
        webhook: None,
    }
}

pub fn upload_settings() -> UploadSettings {
    UploadSettings {
        url_lifetime: Duration::from_secs(60),
        max_download_url_lifetime: Duration::from_secs(600),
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
        outage_log: Arc::default(),
    }
}
