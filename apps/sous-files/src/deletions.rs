//! Deletes the files of completed uploads: the original, and everything that jobs stored next to
//! it. The file of a rejected upload is deleted by its next check instead.

use std::{sync::Arc, time::Duration};

use futures_util::{StreamExt, future::join_all, stream};
use jiff::Timestamp;
use tracing::{info, warn};

use crate::{
    checks::{next_deletion_at, retry_delay},
    model::{EventType, Upload},
    storage::{Bucket, Buckets, MAX_LISTED_KEYS, StorageError},
    store::{Deletion, DeletionEnd, Lease, Leased, Store, Worker},
    telemetry::{Outcome, Telemetry, Work},
    webhooks::upload_event,
    worker::{self, LeaseKeeper, Shutdown},
};

/// Deletions a node runs at the same time for one bucket. Every bucket has its own places, so that
/// one that hangs does not delay the others.
const CONCURRENCY: usize = 16;

/// Files that a deletion deletes at the same time.
const FILES_AT_ONCE: usize = 8;

/// Connections that deletions may have open.
pub fn open_files(buckets: usize) -> usize {
    buckets * CONCURRENCY * FILES_AT_ONCE
}

/// Runs due deletions until the shutdown.
pub async fn run(
    keeper: LeaseKeeper,
    buckets: Arc<Buckets>,
    telemetry: Telemetry,
    shutdown: Shutdown,
) {
    let loops = buckets.iter().map(|(alias, bucket)| {
        let deleter = Deleter {
            store: keeper.store.clone(),
            bucket: Arc::clone(bucket),
            lease_duration: keeper.duration,
        };
        let (alias, telemetry) = (alias.clone(), telemetry.clone());
        let taker = keeper.clone();
        let keeper = keeper.clone();
        worker::run(
            "deletions",
            CONCURRENCY,
            keeper.store.wanted(Worker::Deletions {
                bucket: alias.clone(),
            }),
            Arc::clone(&keeper.outage_log),
            shutdown.clone(),
            async move |limit| {
                let store = &taker.store;
                store.take_deletions(&alias, limit, taker.duration).await
            },
            move |Leased { lease, item }: Leased<Deletion>| {
                let (keeper, deleter) = (keeper.clone(), deleter.clone());
                let traceparent = item.upload.traceparent.clone();
                let deletion = async move {
                    let result = keeper.hold(&lease, deleter.run(&lease, item)).await;
                    result.unwrap_or(Err("interrupted"))
                };
                telemetry
                    .clone()
                    .record_work(Work::Deletion, traceparent, deletion)
            },
        )
    });
    join_all(loops).await;
}

/// Carries the taken deletions of one bucket to their end.
#[derive(Clone)]
struct Deleter {
    store: Store,
    bucket: Arc<Bucket>,
    lease_duration: Duration,
}

impl Deleter {
    async fn run(&self, lease: &Lease, deletion: Deletion) -> Outcome {
        let Deletion {
            upload,
            tries,
            is_reported,
        } = deletion;
        let started_at = Timestamp::now();
        let deleted = if is_reported {
            self.bucket.delete(&upload.key).await
        } else {
            self.delete_files(&upload).await
        };
        let (outcome, recorded) = if let Err(error) = deleted {
            let next = Timestamp::now() + retry_delay(tries);
            warn!(
                upload_id = upload.id,
                bucket = upload.bucket,
                %error,
                "cannot delete the files of an upload"
            );
            let recorded = self.store.postpone_deletion(lease, next).await;
            (Err("failed"), recorded)
        } else {
            let event = (!is_reported).then(|| upload_event(EventType::UploadDeleted, &upload));
            let next = next_deletion_at(&upload, started_at);
            let ended = self
                .store
                .end_deletion(lease, event, next, self.lease_duration);
            match ended.await {
                Ok(DeletionEnd::Repeated) => (Ok("postponed"), Ok(true)),
                ended => {
                    let is_recorded = ended.map(|end| end == DeletionEnd::Recorded);
                    (Ok("deleted"), is_recorded)
                }
            }
        };
        match recorded {
            Ok(true) => {
                if outcome == Ok("deleted") {
                    info!(upload_id = upload.id, "deleted the files of an upload");
                }
                return outcome;
            }
            Ok(false) => warn!(
                upload_id = upload.id,
                "dropped the result of a lost deletion"
            ),
            // It becomes due again when the lease ends.
            Err(error) => {
                warn!(upload_id = upload.id, %error, "cannot record the result of a deletion");
            }
        }
        Err("unrecorded")
    }

    /// Deletes the original first, so that an older node cannot start a job with it any more.
    async fn delete_files(&self, upload: &Upload) -> Result<(), StorageError> {
        self.bucket.delete(&upload.key).await?;
        let prefix = upload.outputs_prefix();
        let mut page = None;
        let mut result = Ok(());
        loop {
            let listed = self.bucket.list(&prefix, page.as_deref(), MAX_LISTED_KEYS);
            let listed = listed.await?;
            if listed.unusable > 0 {
                warn!(
                    upload_id = upload.id,
                    files = listed.unusable,
                    "skipped files whose keys no URL can name"
                );
            }
            let deletions = listed.keys.into_iter();
            let deletions = deletions.map(async |key| self.bucket.delete(&key).await);
            // One that cannot be deleted must not keep the others in the bucket.
            result = stream::iter(deletions)
                .buffer_unordered(FILES_AT_ONCE)
                .fold(result, async |result, deleted| result.and(deleted))
                .await;
            page = listed.next;
            if page.is_none() {
                return result;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::Ordering, time::Duration};

    use tokio::time::{Instant, sleep};

    use super::*;
    use crate::{
        model::{EventType, JobClass},
        storage::testing::MemoryBucket,
        store::testing::{CheckReason, TestDatabase, new_job},
        testing::{LEASE, NO_LIMITS, file, lease_keeper, new_upload},
    };

    const PATIENCE: Duration = Duration::from_secs(20);

    /// A completed upload with an output of its job, next to files of others.
    struct Fixture {
        files: MemoryBucket,
        deleter: Deleter,
        id: String,
        _database: TestDatabase,
    }

    const OUTPUT: &str = "a.png.outputs/web/file.webp";
    const OTHERS: [&str; 3] = ["a.png.outputs-1/x", "a.pngs", "b.png"];

    impl Fixture {
        async fn new() -> Self {
            let files = MemoryBucket::default();
            for key in OTHERS.iter().chain(&["a.png", OUTPUT]) {
                files.put(key, "image/png", "bytes");
            }
            let database = TestDatabase::new();
            let store = database.open().await;
            let upload = new_upload("a.png");
            let id = upload.id.clone();
            store.create_upload(upload, NO_LIMITS).await.unwrap();
            let checks = store.take_checks_for(CheckReason::Schedule, "photos", 1, LEASE);
            let check = checks.await.unwrap().pop().unwrap();
            let jobs = vec![new_job("web")];
            let file = file();
            let completed = store.complete_upload(&check.lease, &file, jobs, vec![]);
            assert!(completed.await.unwrap());
            Self {
                deleter: Deleter {
                    store,
                    bucket: Arc::new(files.start().await),
                    lease_duration: Duration::from_secs(1),
                },
                files,
                id,
                _database: database,
            }
        }

        async fn delete(&self) {
            assert!(!self.deleter.store.delete(&self.id).await.is_done);
        }

        async fn take(&self) -> Option<(Lease, Deletion)> {
            let store = &self.deleter.store;
            let taken = store
                .take_deletions("photos", 1, LEASE)
                .await
                .unwrap()
                .pop();
            taken.map(|taken| (taken.lease, taken.item))
        }

        fn keys(&self) -> Vec<String> {
            self.files.files().into_keys().collect()
        }

        async fn events(&self) -> Vec<String> {
            let details = self.deleter.store.upload("web", &self.id).await;
            let events = details.unwrap().unwrap().events.into_iter();
            events.map(|event| event.kind).collect()
        }
    }

    #[tokio::test]
    async fn deletes_the_file_and_all_its_outputs_but_nothing_else() {
        let fixture = Fixture::new().await;
        fixture.delete().await;
        let (lease, deletion) = fixture.take().await.unwrap();
        assert_eq!(fixture.deleter.run(&lease, deletion).await, Ok("deleted"));
        assert_eq!(fixture.keys(), OTHERS);
        assert_eq!(fixture.events().await, [EventType::UploadDeleted.as_str()]);
        // The URL still works, so the file is deleted once more later.
        assert!(fixture.take().await.is_none());
        let unfinished = fixture.deleter.store.unfinished_uploads().await;
        assert_eq!(unfinished.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn deletes_a_long_stream_page_by_page() {
        let fixture = Fixture::new().await;
        let segments = 2 * MAX_LISTED_KEYS + 1;
        for number in 0..segments {
            let key = format!("a.png.outputs/stream/720_{number:05}.m4s");
            fixture.files.put(&key, "video/iso.segment", "bytes");
        }
        fixture.delete().await;
        let (lease, deletion) = fixture.take().await.unwrap();
        assert_eq!(fixture.deleter.run(&lease, deletion).await, Ok("deleted"));
        assert_eq!(fixture.keys(), OTHERS);
    }

    /// In a URL, the key of the one that stays is `b.png`.
    #[tokio::test]
    async fn never_follows_a_key_out_of_the_outputs() {
        let fixture = Fixture::new().await;
        let trap = "a.png.outputs/../b.png";
        fixture.files.put(trap, "image/png", "bytes");
        fixture.delete().await;
        let (lease, deletion) = fixture.take().await.unwrap();
        assert_eq!(fixture.deleter.run(&lease, deletion).await, Ok("deleted"));
        let mut expected = OTHERS.to_vec();
        expected.push(trap);
        expected.sort_unstable();
        assert_eq!(fixture.keys(), expected);
        assert_eq!(fixture.events().await, [EventType::UploadDeleted.as_str()]);
    }

    /// Its jobs are those of an older node, which does not know that the upload was deleted.
    #[tokio::test]
    async fn deletes_what_a_job_stored_during_the_deletion() {
        let fixture = Fixture::new().await;
        let store = &fixture.deleter.store;
        fixture.delete().await;
        let (lease, deletion) = fixture.take().await.unwrap();
        store.restart_jobs().await;
        let jobs = store.take_jobs("photos", JobClass::Image, 1, LEASE).await;
        assert_eq!(jobs.unwrap().len(), 1);
        assert_eq!(fixture.deleter.run(&lease, deletion).await, Ok("postponed"));
        assert!(fixture.events().await.is_empty());

        // The job has not noticed yet.
        fixture.files.put(OUTPUT, "image/webp", "bytes");
        assert!(fixture.take().await.is_none());
        sleep(fixture.deleter.lease_duration).await;
        let (lease, deletion) = fixture.take().await.unwrap();
        assert_eq!(deletion.tries, 1);
        assert_eq!(fixture.deleter.run(&lease, deletion).await, Ok("deleted"));
        assert_eq!(fixture.keys(), OTHERS);
        assert_eq!(fixture.events().await, [EventType::UploadDeleted.as_str()]);
    }

    #[tokio::test]
    async fn goes_on_after_an_outage_of_the_bucket() {
        let fixture = Fixture::new().await;
        fixture.files.fails.store(true, Ordering::Relaxed);
        let shutdown = Shutdown::default();
        let Deleter { store, bucket, .. } = fixture.deleter.clone();
        let running = tokio::spawn(run(
            lease_keeper(&store, &shutdown),
            Arc::new(Buckets::from([("photos".to_owned(), bucket)])),
            Telemetry::default(),
            shutdown.clone(),
        ));
        fixture.delete().await;
        sleep(Duration::from_millis(500)).await;
        assert_eq!(fixture.keys().len(), OTHERS.len() + 2);
        assert!(fixture.events().await.is_empty());

        fixture.files.fails.store(false, Ordering::Relaxed);
        let started_at = Instant::now();
        while fixture.events().await.is_empty() {
            assert!(started_at.elapsed() < PATIENCE);
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(fixture.keys(), OTHERS);
        shutdown.stop.cancel();
        running.await.unwrap();
    }
}
