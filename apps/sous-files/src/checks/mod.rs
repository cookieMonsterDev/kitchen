//! Looks for the files of waiting uploads and verifies them.

mod schedule;
mod signatures;
mod verification;

use std::{fmt::Display, sync::Arc, time::Duration};

use futures_util::future::join_all;
use jiff::Timestamp;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::{
    config::UploadSettings,
    model::{EventType, File, NewJob, Rejection, Upload, UploadStatus},
    recipes::Recipes,
    storage::{Bucket, Buckets, Parts, StorageError},
    store::{Lease, Leased, Store, StoreError, Worker},
    telemetry::{Outcome, Telemetry, Work},
    webhooks::{completion_events, upload_event},
    worker::{self, LeaseKeeper, Shutdown},
};
use schedule::{DueChecks, next_check_at, retry_at};
use verification::{Finding, inspect};

pub use schedule::{next_deletion_at, retry_delay};
pub use verification::{ImportFinding, inspect_for_import};

/// Checks a node runs at the same time for one bucket. Every bucket has its own places, so
/// that one that hangs does not delay the others. A check mostly waits for two answers of the
/// bucket, so with 100 ms for each, this is enough for 1000 files per second.
pub const CONCURRENCY: usize = 256;

/// How many of them may read a large file to its end. Such files would otherwise take all
/// places, and everything else that arrives in the bucket would wait for hours.
const LARGE_FILE_READS: usize = 32;

/// How long a large file waits when that many are read already.
const LARGE_FILE_DELAY: Duration = Duration::from_secs(5);

/// Runs due checks until the shutdown.
pub async fn run(
    keeper: LeaseKeeper,
    buckets: Arc<Buckets>,
    recipes: Arc<Recipes>,
    settings: UploadSettings,
    telemetry: Telemetry,
    shutdown: Shutdown,
) {
    let loops = buckets.iter().map(|(alias, bucket)| {
        let due_checks = DueChecks::new(
            keeper.store.clone(),
            alias,
            keeper.duration,
            settings.scheduled_checks_per_second,
        );
        let checker = Checker {
            store: keeper.store.clone(),
            bucket: Arc::clone(bucket),
            recipes: Arc::clone(&recipes),
            first_check_after: settings.first_check_after,
            large_file_reads: Arc::new(Semaphore::new(LARGE_FILE_READS)),
        };
        let (keeper, telemetry) = (&keeper, &telemetry);
        let start_check = move |Leased { lease, item }: Leased<Upload>| {
            let keeper = keeper.clone();
            let checker = checker.clone();
            let traceparent = item.traceparent.clone();
            let check = async move {
                let result = keeper.hold(&lease, checker.run(&lease, item)).await;
                result.unwrap_or(Err("interrupted"))
            };
            telemetry
                .clone()
                .record_work(Work::Check, traceparent, check)
        };
        worker::run(
            "checks",
            CONCURRENCY,
            keeper.store.wanted(Worker::Checks {
                bucket: alias.clone(),
            }),
            Arc::clone(&keeper.outage_log),
            shutdown.clone(),
            async move |limit| due_checks.take(limit).await,
            start_check,
        )
    });
    join_all(loops).await;
}

/// Carries the taken checks of one bucket to their end. The methods that record a result
/// return `false` when the lease was lost, in which case they have changed nothing. An
/// [`Outcome`] is only for telemetry.
#[derive(Clone)]
struct Checker {
    store: Store,
    bucket: Arc<Bucket>,
    recipes: Arc<Recipes>,
    first_check_after: Duration,
    large_file_reads: Arc<Semaphore>,
}

impl Checker {
    async fn run(&self, lease: &Lease, upload: Upload) -> Outcome {
        let (outcome, recorded) = match upload.status {
            UploadStatus::Pending | UploadStatus::Expired => self.check(lease, upload).await,
            UploadStatus::Rejected => self.delete_file(lease, &upload).await,
            // Never due: completing it clears its due time, and a signal leaves it alone.
            UploadStatus::Completed => (
                Ok("completed"),
                self.store.postpone_check(lease, None).await,
            ),
        };
        match recorded {
            Ok(true) => return outcome,
            Ok(false) => warn!(upload_id = lease.id, "dropped the result of a lost check"),
            // The upload becomes due again when the lease ends.
            Err(error) => {
                warn!(upload_id = lease.id, %error, "cannot record the result of a check");
            }
        }
        Err("unrecorded")
    }

    async fn check(&self, lease: &Lease, upload: Upload) -> (Outcome, Result<bool, StoreError>) {
        // Read before looking, so that an upload expires only if its file was still absent
        // at the end of the grace period.
        let started_at = Timestamp::now();
        match self.find_file(&upload, started_at).await {
            Ok(Finding::Verified(file)) => match self.new_jobs(&upload) {
                Some(jobs) => (
                    Ok("completed"),
                    self.complete(lease, upload, file, jobs).await,
                ),
                None => {
                    let problem = "its recipe is not configured for this content type";
                    (
                        Err("failed"),
                        self.retry_later(lease, &upload, &problem).await,
                    )
                }
            },
            Ok(Finding::Rejected(rejection)) => {
                (Ok("rejected"), self.reject(lease, upload, rejection).await)
            }
            Ok(Finding::Absent) => self.report_absent(lease, upload, started_at).await,
            Ok(Finding::Postponed) => {
                debug!(upload_id = upload.id, outcome = "postponed", "checked");
                let next = Timestamp::now() + LARGE_FILE_DELAY;
                (
                    Ok("postponed"),
                    self.store.postpone_check(lease, Some(next)).await,
                )
            }
            Err(error) => (
                Err("failed"),
                self.retry_later(lease, &upload, &error).await,
            ),
        }
    }

    /// Inspects the file of the upload. That of a multipart upload is first made from its
    /// parts, if all are there.
    async fn find_file(&self, upload: &Upload, now: Timestamp) -> Result<Finding, StorageError> {
        let Some(multipart) = &upload.multipart else {
            return inspect(&self.bucket, upload, &self.large_file_reads).await;
        };
        let (bucket, key) = (&self.bucket, &upload.key);
        let parts = bucket.join_parts(key, multipart, upload.size).await?;
        // This also finds a file whose parts were joined by a check that could not record it.
        let finding = inspect(bucket, upload, &self.large_file_reads).await?;
        let is_waiting = match finding {
            Finding::Absent => now < upload.checks_end_at,
            Finding::Postponed => true,
            Finding::Verified(_) | Finding::Rejected(_) => false,
        };
        // Before the result is recorded, so that a crash in between leaves no parts behind.
        if parts == Parts::Kept && !is_waiting {
            let aborted = bucket.abort_multipart(key, multipart).await;
            if let Err(error) = aborted {
                warn!(upload_id = upload.id, %error, "cannot abort a multipart upload");
            }
        }
        Ok(finding)
    }

    /// Returns `None` when the recipe was removed or changed after the upload was created.
    fn new_jobs(&self, upload: &Upload) -> Option<Vec<NewJob>> {
        let Some(name) = &upload.recipe else {
            return Some(Vec::new());
        };
        self.recipes.named(name)?.new_jobs(&upload.content_type)
    }

    async fn complete(
        &self,
        lease: &Lease,
        mut upload: Upload,
        file: File,
        jobs: Vec<NewJob>,
    ) -> Result<bool, StoreError> {
        upload.status = UploadStatus::Completed;
        upload.file = Some(file.clone());
        let events = completion_events(&upload, &jobs);
        let is_recorded = self
            .store
            .complete_upload(lease, &file, jobs, events)
            .await?;
        if is_recorded {
            info!(upload_id = upload.id, outcome = "completed", "checked");
        }
        Ok(is_recorded)
    }

    async fn reject(
        &self,
        lease: &Lease,
        mut upload: Upload,
        rejection: Rejection,
    ) -> Result<bool, StoreError> {
        upload.status = UploadStatus::Rejected;
        upload.rejection = Some(rejection.clone());
        let deletes_file = !self.bucket.config.keeps_rejected;
        let event = upload_event(EventType::UploadRejected, &upload);
        let is_recorded = self
            .store
            .reject_upload(lease, &rejection, deletes_file, event)
            .await?;
        if is_recorded {
            info!(
                upload_id = upload.id,
                outcome = "rejected",
                code = rejection.code,
                "checked"
            );
        }
        Ok(is_recorded)
    }

    async fn report_absent(
        &self,
        lease: &Lease,
        mut upload: Upload,
        now: Timestamp,
    ) -> (Outcome, Result<bool, StoreError>) {
        let is_pending = upload.status == UploadStatus::Pending;
        if !is_pending || now < upload.checks_end_at {
            debug!(upload_id = upload.id, outcome = "absent", "checked");
            let next = is_pending.then(|| next_check_at(&upload, self.first_check_after, now));
            return (Ok("absent"), self.store.postpone_check(lease, next).await);
        }
        upload.status = UploadStatus::Expired;
        let event = upload_event(EventType::UploadExpired, &upload);
        let recorded = self.store.expire_upload(lease, event).await;
        if let Ok(true) = recorded {
            info!(upload_id = upload.id, outcome = "expired", "checked");
        }
        (Ok("expired"), recorded)
    }

    async fn delete_file(
        &self,
        lease: &Lease,
        upload: &Upload,
    ) -> (Outcome, Result<bool, StoreError>) {
        if self.bucket.config.keeps_rejected && upload.deleted_at.is_none() {
            return (Ok("rejected"), self.store.record_file_kept(lease).await);
        }
        let started_at = Timestamp::now();
        let mut result = Ok(());
        // Otherwise the check that rejected the file did this.
        if let Some(multipart) = &upload.multipart
            && upload.is_cancelled()
        {
            result = self.bucket.abort_multipart(&upload.key, multipart).await;
        }
        let deleted = self.bucket.delete(&upload.key).await;
        if let Err(error) = result.and(deleted) {
            return (Err("failed"), self.retry_later(lease, upload, &error).await);
        }
        info!(upload_id = upload.id, "deleted a rejected file");
        let next = next_deletion_at(upload, started_at);
        let recorded = self.store.record_file_deleted(lease, next).await;
        (Ok("deleted"), recorded)
    }

    /// A failure says nothing about the file, so it changes only the time of the next try.
    async fn retry_later(
        &self,
        lease: &Lease,
        upload: &Upload,
        error: &impl Display,
    ) -> Result<bool, StoreError> {
        let next = retry_at(upload, Timestamp::now());
        warn!(
            upload_id = upload.id,
            bucket = upload.bucket,
            %error,
            is_retried = next.is_some(),
            "cannot finish a check"
        );
        self.store.retry_check(lease, next).await
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine, prelude::BASE64_STANDARD};
    use sha2::{Digest, Sha256};
    use tokio::{
        net::TcpListener,
        time::{sleep, timeout},
    };

    use super::*;
    use crate::{
        config::{BucketConfig, Provider},
        model::{DeliveryScope, EventStatus, Multipart, NewUpload},
        storage::testing::{MemoryBucket, scripted_bucket},
        store::{
            UploadDetails,
            testing::{CheckReason, TestDatabase},
        },
        testing::{
            LEASE, NO_LIMITS, bucket_config, file, lease_keeper, new_upload, recipe,
            upload_settings, url_of,
        },
    };

    const UNREACHABLE: &str = "http://127.0.0.1:1";

    fn bucket_at(endpoint: &str) -> Bucket {
        let config = bucket_config(Provider::Garage, endpoint);
        Bucket::new(config, reqwest::Client::new())
    }

    fn bucket_that_keeps_rejected() -> Bucket {
        let config = BucketConfig {
            keeps_rejected: true,
            ..bucket_config(Provider::Garage, UNREACHABLE)
        };
        Bucket::new(config, reqwest::Client::new())
    }

    struct Fixture {
        checker: Checker,
        _database: TestDatabase,
    }

    impl Fixture {
        /// Its bucket cannot be reached.
        async fn new() -> Self {
            Self::with_bucket(bucket_at(UNREACHABLE)).await
        }

        async fn with_bucket(bucket: Bucket) -> Self {
            let database = TestDatabase::new();
            Self {
                checker: Checker {
                    store: database.open().await,
                    bucket: Arc::new(bucket),
                    recipes: Arc::default(),
                    first_check_after: Duration::ZERO,
                    large_file_reads: Arc::new(Semaphore::new(1)),
                },
                _database: database,
            }
        }

        async fn create(&self) -> String {
            self.create_with(new_upload("a.png")).await
        }

        /// It has no age yet, so postponed checks are due at once.
        async fn create_with(&self, mut upload: NewUpload) -> String {
            upload.created_at += Duration::from_secs(60);
            let id = upload.id.clone();
            let store = &self.checker.store;
            store.create_upload(upload, NO_LIMITS).await.unwrap();
            id
        }

        async fn take(&self, reason: CheckReason) -> Option<(Lease, Upload)> {
            let mut taken = self
                .checker
                .store
                .take_checks_for(reason, "photos", 10, LEASE)
                .await
                .unwrap();
            assert!(taken.len() <= 1);
            taken.pop().map(|taken| (taken.lease, taken.item))
        }

        async fn read(&self, id: &str) -> (Upload, Vec<String>) {
            let UploadDetails { upload, events, .. } =
                self.checker.store.upload("web", id).await.unwrap().unwrap();
            assert!(events.iter().all(|e| e.status == EventStatus::Pending));
            (upload, events.into_iter().map(|event| event.kind).collect())
        }

        async fn signal(&self, id: &str) {
            self.checker.store.request_check("web", id).await.unwrap();
        }

        async fn assert_nothing_is_due(&self) {
            for reason in [CheckReason::Signal, CheckReason::Schedule] {
                assert!(self.take(reason).await.is_none(), "{reason:?}");
            }
        }

        /// The first retry is due after a second.
        async fn wait_for_retry(&self) {
            assert!(self.take(CheckReason::Schedule).await.is_none());
            sleep(Duration::from_millis(1100)).await;
            assert!(self.take(CheckReason::Schedule).await.is_some());
        }

        async fn expire(&self, id: &str) {
            let (lease, upload) = self.take(CheckReason::Schedule).await.unwrap();
            assert_eq!(upload.id, id);
            let end = upload.checks_end_at;
            let result = self.checker.report_absent(&lease, upload, end).await;
            assert!(matches!(result, (Ok("expired"), Ok(true))));
        }
    }

    fn rejection() -> Rejection {
        Rejection {
            code: "size_mismatch".to_owned(),
            message: "too small".to_owned(),
        }
    }

    #[tokio::test]
    async fn runs_due_checks_until_the_shutdown() {
        let bucket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = Fixture::with_bucket(bucket_at(&url_of(&bucket))).await;
        let id = fixture.create().await;
        let shutdown = Shutdown::default();
        let running = tokio::spawn(run(
            lease_keeper(&fixture.checker.store, &shutdown),
            Arc::new(Buckets::from([(
                "photos".to_owned(),
                Arc::clone(&fixture.checker.bucket),
            )])),
            Arc::default(),
            upload_settings(),
            Telemetry::default(),
            shutdown.clone(),
        ));

        let (request, _) = bucket.accept().await.unwrap();
        shutdown.stop.cancel();
        drop((request, bucket));
        running.await.unwrap();
        // The check that was under way ended and gave its lease back.
        fixture.signal(&id).await;
        assert!(fixture.take(CheckReason::Signal).await.is_some());
    }

    #[tokio::test]
    async fn a_bucket_that_hangs_does_not_delay_another() {
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let buckets = [("photos", &silent), ("videos", &other)]
            .map(|(alias, listener)| (alias.to_owned(), Arc::new(bucket_at(&url_of(listener)))));
        let database = TestDatabase::new();
        let store = database.open().await;
        let create = async |bucket: &str, key: String| {
            let upload = NewUpload {
                bucket: bucket.to_owned(),
                ..new_upload(&key)
            };
            let id = upload.id.clone();
            store.create_upload(upload, NO_LIMITS).await.unwrap();
            store.request_check("web", &id).await.unwrap();
        };
        for number in 0..2 * CONCURRENCY {
            create("photos", format!("{number}.png")).await;
        }
        let shutdown = Shutdown::default();
        tokio::spawn(run(
            lease_keeper(&store, &shutdown),
            Arc::new(Buckets::from(buckets)),
            Arc::default(),
            upload_settings(),
            Telemetry::default(),
            shutdown.clone(),
        ));
        for _ in 0..CONCURRENCY {
            silent.accept().await.unwrap();
        }

        create("videos", "a.mp4".to_owned()).await;
        let asked = timeout(Duration::from_secs(1), other.accept()).await;
        asked.expect("the other bucket is checked").unwrap();
        shutdown.stop.cancel();
        shutdown.abort.cancel();
    }

    #[tokio::test]
    async fn completes_an_upload_and_reports_the_file_ready() {
        let fixture = Fixture::new().await;
        let id = fixture.create().await;
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        let checker = &fixture.checker;
        assert!(
            checker
                .complete(&lease, upload.clone(), file(), vec![])
                .await
                .unwrap()
        );

        let (completed, events) = fixture.read(&id).await;
        assert_eq!(completed.status, UploadStatus::Completed);
        assert_eq!(completed.file, Some(file()));
        assert_eq!(
            events,
            [
                EventType::UploadCompleted.as_str(),
                EventType::FileReady.as_str()
            ]
        );
        let delivery = checker.store.take_deliveries(&DeliveryScope::All, 1, LEASE);
        let delivery = delivery.await.unwrap();
        let payload = &delivery[0].item.payload;
        assert!(payload.contains("\"status\":\"completed\""), "{payload}");

        assert!(
            !checker
                .complete(&lease, upload, file(), vec![])
                .await
                .unwrap()
        );
    }

    fn recipes() -> Arc<Recipes> {
        let recipe = recipe("photo", &[], &["web", "archive"]);
        Arc::new(Recipes(vec![recipe]))
    }

    /// The bucket has its file.
    async fn fixture_with_recipe(content_type: &str) -> (Fixture, String) {
        let files = MemoryBucket::default();
        files.put("a.png", content_type, [0; 42].as_slice());
        let fixture = Fixture::with_bucket(files.start().await).await;
        let upload = NewUpload {
            recipe: Some("photo".to_owned()),
            content_type: content_type.to_owned(),
            ..new_upload("a.png")
        };
        let id = fixture.create_with(upload).await;
        (fixture, id)
    }

    #[tokio::test]
    async fn leaves_the_report_of_a_ready_file_to_its_jobs() {
        let (mut fixture, id) = fixture_with_recipe("image/avif").await;
        fixture.checker.recipes = recipes();
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        assert_eq!(fixture.checker.run(&lease, upload).await, Ok("completed"));

        let details = fixture.checker.store.upload("web", &id).await;
        let details = details.unwrap().unwrap();
        let names: Vec<_> = details.jobs.iter().map(|job| job.name.as_str()).collect();
        assert_eq!(names, ["web", "archive"]);
        let events: Vec<_> = details.events.into_iter().map(|e| e.kind).collect();
        assert_eq!(events, [EventType::UploadCompleted.as_str()]);
    }

    #[tokio::test]
    async fn waits_for_a_recipe_that_is_not_configured_for_the_file() {
        for (content_type, recipes) in [
            ("image/avif", Arc::default()),
            ("application/pdf", recipes()),
        ] {
            let (mut fixture, id) = fixture_with_recipe(content_type).await;
            fixture.checker.recipes = recipes;
            let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
            assert_eq!(fixture.checker.run(&lease, upload).await, Err("failed"));

            let (waiting, events) = fixture.read(&id).await;
            assert_eq!(waiting.status, UploadStatus::Pending);
            assert!(events.is_empty());
            fixture.wait_for_retry().await;
        }
    }

    #[tokio::test]
    async fn an_absent_file_expires_the_upload_only_after_the_grace_period() {
        let fixture = Fixture::new().await;
        let id = fixture.create().await;
        let checker = &fixture.checker;
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        let now = Timestamp::now();
        let result = checker.report_absent(&lease, upload, now).await;
        assert!(matches!(result, (Ok("absent"), Ok(true))));
        assert_eq!(fixture.read(&id).await.0.status, UploadStatus::Pending);

        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        let end = upload.checks_end_at;
        let result = checker.report_absent(&lease, upload, end).await;
        assert!(matches!(result, (Ok("expired"), Ok(true))));
        let (expired, events) = fixture.read(&id).await;
        assert_eq!(expired.status, UploadStatus::Expired);
        assert_eq!(events, [EventType::UploadExpired.as_str()]);
        assert!(fixture.take(CheckReason::Schedule).await.is_none());
    }

    #[tokio::test]
    async fn a_late_signal_checks_an_expired_upload_once_more() {
        let fixture = Fixture::new().await;
        let id = fixture.create().await;
        fixture.expire(&id).await;

        fixture.signal(&id).await;
        let (lease, upload) = fixture.take(CheckReason::Signal).await.unwrap();
        let now = Timestamp::now();
        let checker = &fixture.checker;
        let result = checker.report_absent(&lease, upload, now).await;
        assert!(matches!(result, (Ok("absent"), Ok(true))));
        let (expired, events) = fixture.read(&id).await;
        assert_eq!(expired.status, UploadStatus::Expired);
        assert_eq!(events, [EventType::UploadExpired.as_str()]);
        assert!(fixture.take(CheckReason::Schedule).await.is_none());

        fixture.signal(&id).await;
        let (lease, upload) = fixture.take(CheckReason::Signal).await.unwrap();
        assert!(
            checker
                .complete(&lease, upload, file(), vec![])
                .await
                .unwrap()
        );
        assert_eq!(fixture.read(&id).await.0.status, UploadStatus::Completed);
    }

    #[tokio::test]
    async fn a_failing_bucket_changes_nothing_but_the_next_check() {
        let fixture = Fixture::new().await;
        let id = fixture.create().await;
        let (lease, mut upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        upload.checks_end_at = upload.created_at;
        assert_eq!(fixture.checker.run(&lease, upload).await, Err("failed"));

        let (waiting, events) = fixture.read(&id).await;
        assert_eq!(waiting.status, UploadStatus::Pending);
        assert!(events.is_empty());
        fixture.wait_for_retry().await;
    }

    /// Only the owner of an S3 bucket can archive a file, and can also restore it.
    #[tokio::test]
    async fn never_deletes_an_archived_file_at_s3() {
        const FILE: &str = "hello";
        let script = |operation: &str| match operation {
            "HEAD" => (200, FILE),
            _ => (403, "<Code>InvalidObjectState</Code>"),
        };
        let (bucket, requests) = scripted_bucket(Provider::Aws, script).await;
        let fixture = Fixture::with_bucket(bucket).await;
        let upload = NewUpload {
            content_type: "text/plain".to_owned(),
            size: FILE.len() as u64,
            ..new_upload("a.txt")
        };
        let id = fixture.create_with(upload).await;
        let (lease, mut upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        // Not even at the end of the grace period.
        upload.checks_end_at = upload.created_at;
        assert_eq!(fixture.checker.run(&lease, upload).await, Err("failed"));

        let (waiting, events) = fixture.read(&id).await;
        assert_eq!(waiting.status, UploadStatus::Pending);
        assert!(events.is_empty());
        assert_eq!(requests.take_operations(), ["HEAD", "GET"]);
    }

    #[tokio::test]
    async fn a_large_file_waits_while_too_many_are_read() {
        let bytes = vec![0; 17 << 20];
        let files = MemoryBucket::default();
        files.put("a.bin", "application/x-test", bytes.clone());
        let fixture = Fixture::with_bucket(files.start().await).await;
        let upload = NewUpload {
            content_type: "application/x-test".to_owned(),
            size: bytes.len() as u64,
            checksum_sha256: Some(BASE64_STANDARD.encode(Sha256::digest(&bytes))),
            ..new_upload("a.bin")
        };
        let id = fixture.create_with(upload).await;
        let checker = &fixture.checker;
        let reads = Arc::clone(&checker.large_file_reads);
        let other_read = reads.try_acquire().unwrap();
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        assert_eq!(checker.run(&lease, upload).await, Ok("postponed"));
        fixture.assert_nothing_is_due().await;
        assert_eq!(fixture.read(&id).await.0.status, UploadStatus::Pending);

        drop(other_read);
        fixture.signal(&id).await;
        let (lease, upload) = fixture.take(CheckReason::Signal).await.unwrap();
        // Waiting did not count as a failure.
        assert_eq!(upload.tries, 1);
        assert_eq!(checker.run(&lease, upload).await, Ok("completed"));
    }

    /// An upload of 42 bytes in two parts.
    fn new_multipart_upload() -> NewUpload {
        NewUpload {
            multipart: Some(Multipart {
                id: "id".to_owned(),
                part_size: 40,
            }),
            ..new_upload("a.png")
        }
    }

    const NO_PARTS: (u16, &str) = (200, "<ListPartsResult></ListPartsResult>");

    #[tokio::test]
    async fn aborts_a_multipart_upload_when_it_expires() {
        // An upload expires even if the provider refuses to abort.
        for abort_status in [204, 403] {
            let script = move |operation: &str| match operation {
                "GET uploadId" => NO_PARTS,
                "DELETE uploadId" => (abort_status, ""),
                _ => (404, "<Code>NoSuchKey</Code>"),
            };
            let (bucket, requests) = scripted_bucket(Provider::Garage, script).await;
            let fixture = Fixture::with_bucket(bucket).await;
            let id = fixture.create_with(new_multipart_upload()).await;
            let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
            assert_eq!(fixture.checker.run(&lease, upload).await, Ok("absent"));
            let look = ["GET uploadId", "HEAD", "GET"];
            assert_eq!(requests.take_operations(), look);

            let (lease, mut upload) = fixture.take(CheckReason::Schedule).await.unwrap();
            upload.checks_end_at = upload.created_at - Duration::from_secs(60);
            assert_eq!(fixture.checker.run(&lease, upload).await, Ok("expired"));
            let operations = requests.take_operations();
            assert_eq!(operations, [&look[..], &["DELETE uploadId"]].concat());
            assert_eq!(fixture.read(&id).await.0.status, UploadStatus::Expired);
        }
    }

    #[tokio::test]
    async fn verifies_a_file_that_was_not_made_from_the_parts() {
        const FILE: &str = "another file";
        let script = |operation: &str| match operation {
            "GET uploadId" => NO_PARTS,
            "DELETE uploadId" => (204, ""),
            _ => (200, FILE),
        };
        let (bucket, requests) = scripted_bucket(Provider::Garage, script).await;
        let fixture = Fixture::with_bucket(bucket).await;
        let id = fixture.create_with(new_multipart_upload()).await;
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        assert_eq!(fixture.checker.run(&lease, upload).await, Ok("rejected"));
        let (rejected, _) = fixture.read(&id).await;
        assert_eq!(rejected.rejection.unwrap().code, "size_mismatch");
        assert_eq!(
            requests.take_operations().last().unwrap(),
            "DELETE uploadId"
        );
    }

    #[tokio::test]
    async fn waits_when_the_parts_cannot_be_joined() {
        let script = |operation: &str| match operation {
            "GET uploadId" => (503, "<Code>SlowDown</Code>"),
            _ => (404, "<Code>NoSuchKey</Code>"),
        };
        let (bucket, requests) = scripted_bucket(Provider::Garage, script).await;
        let fixture = Fixture::with_bucket(bucket).await;
        let id = fixture.create_with(new_multipart_upload()).await;
        let (lease, mut upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        upload.checks_end_at = upload.created_at;
        assert_eq!(fixture.checker.run(&lease, upload).await, Err("failed"));
        assert_eq!(fixture.read(&id).await.0.status, UploadStatus::Pending);
        assert_eq!(requests.take_operations(), ["GET uploadId"]);
    }

    #[tokio::test]
    async fn a_failed_deletion_is_tried_again() {
        let fixture = Fixture::new().await;
        let id = fixture.create().await;
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        let checker = &fixture.checker;
        assert!(checker.reject(&lease, upload, rejection()).await.unwrap());

        let (lease, upload) = fixture.take(CheckReason::Signal).await.unwrap();
        assert_eq!(upload.status, UploadStatus::Rejected);
        assert_eq!(checker.run(&lease, upload).await, Err("failed"));
        fixture.wait_for_retry().await;
        assert_eq!(
            fixture.read(&id).await.1,
            [EventType::UploadRejected.as_str()]
        );
    }

    #[tokio::test]
    async fn keeps_a_rejected_file_even_when_a_signal_arrived_during_its_check() {
        let fixture = Fixture::with_bucket(bucket_that_keeps_rejected()).await;
        let id = fixture.create().await;
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        fixture.signal(&id).await;
        let checker = &fixture.checker;
        assert!(checker.reject(&lease, upload, rejection()).await.unwrap());

        fixture.assert_nothing_is_due().await;
        let (rejected, events) = fixture.read(&id).await;
        assert_eq!(rejected.rejection, Some(rejection()));
        assert_eq!(events, [EventType::UploadRejected.as_str()]);
    }

    /// Also when the bucket keeps rejected files.
    #[tokio::test]
    async fn aborts_and_deletes_a_cancelled_upload() {
        for (abort_status, expected) in [(204, Ok("deleted")), (503, Err("failed"))] {
            let script = move |operation: &str| match operation {
                "DELETE uploadId" => (abort_status, ""),
                _ => (204, ""),
            };
            let (mut bucket, requests) = scripted_bucket(Provider::Garage, script).await;
            bucket.config.keeps_rejected = true;
            let fixture = Fixture::with_bucket(bucket).await;
            let id = fixture.create_with(new_multipart_upload()).await;
            let store = &fixture.checker.store;
            store.delete(&id).await;

            let (lease, upload) = fixture.take(CheckReason::Signal).await.unwrap();
            assert_eq!(fixture.checker.run(&lease, upload).await, expected);
            assert_eq!(requests.take_operations(), ["DELETE uploadId", "DELETE"]);
            let deleted = store.delete(&id).await;
            assert_eq!(deleted.is_done, expected.is_ok());
        }
    }

    /// An upload in a bucket that has its file, which was just rejected.
    async fn rejected(files: &MemoryBucket, keeps_rejected: bool) -> (Fixture, String) {
        files.put("a.png", "image/png", "rejected");
        let mut bucket = files.start().await;
        bucket.config.keeps_rejected = keeps_rejected;
        let fixture = Fixture::with_bucket(bucket).await;
        let id = fixture.create().await;
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        let checker = &fixture.checker;
        assert!(checker.reject(&lease, upload, rejection()).await.unwrap());
        (fixture, id)
    }

    /// The setting of the bucket may change after the file was kept, and before it would have been
    /// deleted.
    #[tokio::test]
    async fn deletes_a_kept_file_only_after_a_request() {
        for (keeps_first, keeps_later) in [(true, true), (true, false), (false, true)] {
            let files = MemoryBucket::default();
            let (mut fixture, id) = rejected(&files, keeps_first).await;
            let mut bucket = files.start().await;
            bucket.config.keeps_rejected = keeps_later;
            fixture.checker.bucket = Arc::new(bucket);
            let checker = &fixture.checker;
            if !keeps_first {
                let (lease, upload) = fixture.take(CheckReason::Signal).await.unwrap();
                assert_eq!(checker.run(&lease, upload).await, Ok("rejected"));
            }
            fixture.assert_nothing_is_due().await;
            assert_eq!(files.files().len(), 1);

            assert!(!checker.store.delete(&id).await.is_done);
            let (lease, upload) = fixture.take(CheckReason::Signal).await.unwrap();
            assert_eq!(upload.rejection, Some(rejection()));
            assert_eq!(checker.run(&lease, upload).await, Ok("deleted"));
            assert!(files.files().is_empty());
            assert!(checker.store.delete(&id).await.is_done);
        }
    }

    /// Whoever stored it, also if the bucket has kept rejected files since, before or after the
    /// second deletion would have come.
    #[tokio::test]
    async fn deletes_no_later_file_at_the_key_of_a_rejected_upload() {
        for has_second_deletion in [false, true] {
            let files = MemoryBucket::default();
            let (mut fixture, id) = rejected(&files, false).await;
            let (lease, mut upload) = fixture.take(CheckReason::Signal).await.unwrap();
            // Its last deletion is this one, or it is due at once.
            upload.checks_end_at = if has_second_deletion {
                Timestamp::now() - Duration::from_secs(59)
            } else {
                Timestamp::now() - Duration::from_secs(3600)
            };
            let checker = &fixture.checker;
            assert_eq!(checker.run(&lease, upload).await, Ok("deleted"));
            assert!(files.files().is_empty());

            files.put("a.png", "image/png", "of the backend");
            let mut bucket = files.start().await;
            bucket.config.keeps_rejected = true;
            fixture.checker.bucket = Arc::new(bucket);
            let checker = &fixture.checker;
            if has_second_deletion {
                sleep(Duration::from_secs(1)).await;
                let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
                assert_eq!(checker.run(&lease, upload).await, Ok("rejected"));
            }
            let deleted = checker.store.delete(&id).await;
            assert!(deleted.is_done);
            assert!(deleted.upload.deleted_at.is_some());
            fixture.assert_nothing_is_due().await;
            assert_eq!(files.files().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_signal_during_the_completing_check_changes_nothing() {
        let fixture = Fixture::new().await;
        let id = fixture.create().await;
        let (lease, upload) = fixture.take(CheckReason::Schedule).await.unwrap();
        fixture.signal(&id).await;
        let checker = &fixture.checker;
        assert!(
            checker
                .complete(&lease, upload, file(), vec![])
                .await
                .unwrap()
        );

        fixture.assert_nothing_is_due().await;
        let (completed, events) = fixture.read(&id).await;
        assert_eq!(completed.status, UploadStatus::Completed);
        assert_eq!(
            events,
            [
                EventType::UploadCompleted.as_str(),
                EventType::FileReady.as_str()
            ]
        );
    }
}
