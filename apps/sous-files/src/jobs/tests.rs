use std::{
    io, os::unix::fs::symlink, path::PathBuf, sync::atomic::Ordering, time::Duration, time::Instant,
};

use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle, time::sleep};

use super::*;
use crate::{
    config::{ClassSettings, Provider},
    media::Limits,
    model::{File, Job, JobStatus, NewUpload},
    storage::testing::MemoryBucket,
    store::{
        UploadDetails,
        testing::{CheckReason, TestDatabase, new_job},
    },
    testing::{LEASE, NO_LIMITS, bucket_config, file, lease_keeper, new_upload, url_of},
};

const PATIENCE: Duration = Duration::from_secs(10);

const LIMITS: Limits = Limits {
    timeout: Duration::from_secs(5),
    memory_bytes: 1 << 30,
    max_pixels: 1_000_000,
    max_file_bytes: 1 << 20,
    playback: None,
};

/// Does what the contents of the file say instead of running ffmpeg.
fn follow_instructions(
    conversion: Conversion<'_>,
) -> BoxFuture<'_, Result<Vec<Stage>, MediaError>> {
    Box::pin(async move {
        let instruction =
            std::fs::read_to_string(conversion.source.directory.join(media::INPUT)).unwrap();
        if instruction == "be invalid" {
            return Err(MediaError::InvalidFile("not an image".to_owned()));
        }
        let media = conversion.media.insert(media(4, 3)).clone();
        let output = conversion.source.directory.join(media::OUTPUT);
        let path = |name| output.join(name);
        std::fs::write(path(STARTED), "").unwrap();
        match instruction.as_str() {
            "succeed" => {}
            "fail" => return Err(MediaError::Failed("exit status 1".to_owned())),
            "be missing" => return Err(MediaError::Environment(io::ErrorKind::NotFound.into())),
            "wait" => {
                while !path(FINISH).exists() {
                    sleep(Duration::from_millis(5)).await;
                }
            }
            "make nothing" => return Ok(Vec::new()),
            "link to a secret" => symlink("/etc/passwd", path("small.webp")).unwrap(),
            "stream" | "stream without its end" => {
                return Ok(stream(&output, instruction == "stream"));
            }
            other => panic!("{other}"),
        }
        let mut products = Vec::new();
        for name in ["small.webp", "large.webp"] {
            if !path(name).is_symlink() {
                std::fs::write(path(name), name).unwrap();
            }
            products.push(Product {
                name: name.to_owned(),
                content_type: "image/webp",
                media: Some(media.clone()),
            });
        }
        Ok(vec![products])
    })
}

/// Segments, their playlists, and the playlist that names those.
fn stream(output: &Path, is_complete: bool) -> Vec<Stage> {
    let product = |name: &str| {
        if is_complete || name != "2.m4s" {
            std::fs::write(output.join(name), name).unwrap();
        }
        Product {
            name: name.to_owned(),
            content_type: "video/mp4",
            media: name.ends_with("m3u8").then(|| media(4, 3)),
        }
    };
    let stage = |names: &[&str]| names.iter().map(|name| product(name)).collect();
    vec![
        stage(&["1.m4s", "2.m4s"]),
        stage(&["360.m3u8", "720.m3u8"]),
        stage(&["master.m3u8"]),
    ]
}

/// Files in the output directory of a job that waits.
const STARTED: &str = "started";
const FINISH: &str = "finish";

fn media(width: u32, height: u32) -> Media {
    Media {
        width: Some(width),
        height: Some(height),
        ..Media::default()
    }
}

/// A node with an empty bucket in memory.
struct Fixture {
    store: Store,
    files: MemoryBucket,
    bucket: Arc<Bucket>,
    temp: TempDir,
    shutdown: Shutdown,
    _database: TestDatabase,
}

impl Fixture {
    async fn new() -> Self {
        let database = TestDatabase::new();
        let files = MemoryBucket::default();
        Self {
            store: database.open().await,
            bucket: Arc::new(files.start().await),
            files,
            temp: tempfile::tempdir().unwrap(),
            shutdown: Shutdown::default(),
            _database: database,
        }
    }

    /// Completes an upload of a file with this instruction and one job, and returns its ID.
    async fn queue(&self, bucket: &str, key: &str, instruction: &str) -> String {
        let bytes = instruction.to_owned();
        self.files.put(key, "image/png", bytes);
        let upload = NewUpload {
            bucket: bucket.to_owned(),
            ..new_upload(key)
        };
        let id = upload.id.clone();
        let store = &self.store;
        store.create_upload(upload, NO_LIMITS).await.unwrap();
        let checks = store.take_checks_for(CheckReason::Schedule, bucket, 1, LEASE);
        let lease = &checks.await.unwrap()[0].lease;
        let file = File {
            size: instruction.len() as u64,
            ..file()
        };
        let completed = store.complete_upload(lease, &file, vec![new_job("web")], vec![]);
        assert!(completed.await.unwrap());
        id
    }

    async fn take(&self) -> (Lease, JobWork) {
        let taken = self.store.take_jobs("photos", JobClass::Image, 1, LEASE);
        let Leased { lease, item } = taken.await.unwrap().pop().expect("a job is due");
        (lease, item)
    }

    fn runner(&self) -> Runner {
        let class = ClassSettings {
            concurrency: 1.try_into().unwrap(),
            limits: LIMITS,
        };
        Runner {
            keeper: lease_keeper(&self.store, &self.shutdown),
            bucket: Arc::clone(&self.bucket),
            workspace: Arc::new(Workspace::create(self.temp.path()).unwrap()),
            slots: Arc::new(Semaphore::new(1)),
            settings: ProcessingSettings {
                image: class,
                video: class,
            },
            process: follow_instructions,
        }
    }

    /// Takes the only job and carries it to its end.
    async fn run_one(&self, instruction: &str) -> (Outcome, UploadDetails) {
        let id = self.queue("photos", "cat.png", instruction).await;
        let (lease, job) = self.take().await;
        let outcome = self.runner().run(lease, job).await;
        assert_eq!(self.job_directories(), Vec::<PathBuf>::new());
        (outcome, self.read(&id).await)
    }

    fn start(&self, buckets: Buckets, concurrency: u32) -> JoinHandle<()> {
        let class = ClassSettings {
            concurrency: concurrency.try_into().unwrap(),
            limits: LIMITS,
        };
        let settings = ProcessingSettings {
            image: class,
            video: class,
        };
        tokio::spawn(run_with(
            follow_instructions,
            lease_keeper(&self.store, &self.shutdown),
            Arc::new(buckets),
            settings,
            Workspace::create(self.temp.path()).unwrap(),
            Telemetry::default(),
            self.shutdown.clone(),
        ))
    }

    fn photos(&self) -> Buckets {
        Buckets::from([("photos".to_owned(), Arc::clone(&self.bucket))])
    }

    async fn read(&self, id: &str) -> UploadDetails {
        self.store.upload("web", id).await.unwrap().unwrap()
    }

    async fn wait_for_end(&self, id: &str) -> Job {
        let started_at = Instant::now();
        loop {
            let job = self.read(id).await.jobs.pop().unwrap();
            if job.status != JobStatus::Pending {
                return job;
            }
            assert!(started_at.elapsed() < PATIENCE, "{job:?}");
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn job_directories(&self) -> Vec<PathBuf> {
        let mut directories = Vec::new();
        for node in std::fs::read_dir(self.temp.path()).unwrap() {
            let entries = std::fs::read_dir(node.unwrap().path()).unwrap();
            let paths = entries.map(|entry| entry.unwrap().path());
            directories.extend(paths.filter(|path| path.is_dir()));
        }
        directories
    }

    /// The output directories of the jobs that hold a slot.
    async fn wait_for_running(&self, count: usize) -> Vec<PathBuf> {
        let started_at = Instant::now();
        loop {
            let outputs = self.job_directories().into_iter().map(|d| d.join("output"));
            let running: Vec<_> = outputs.filter(|o| o.join(STARTED).exists()).collect();
            if running.len() == count {
                return running;
            }
            assert!(started_at.elapsed() < PATIENCE, "{running:?}");
            sleep(Duration::from_millis(5)).await;
        }
    }
}

fn event_types(details: &UploadDetails) -> Vec<&str> {
    let events = details.events.iter();
    events.map(|event| event.kind.as_str()).collect()
}

#[tokio::test]
async fn stores_the_outputs_and_records_them() {
    let fixture = Fixture::new().await;
    // Only possible when both are sent at the same time.
    let wait = ["/small.webp", "/large.webp"];
    fixture.files.waits.lock().unwrap().push(wait);
    let (outcome, details) = fixture.run_one("succeed").await;
    assert_eq!(outcome, Ok("completed"));

    let stored = fixture.files.files();
    let outputs = ["small.webp", "large.webp"].map(|name| {
        let key = format!("cat.png.outputs/web/{name}");
        assert_eq!(stored[&key].bytes, name);
        assert_eq!(stored[&key].content_type, "image/webp");
        Output {
            key,
            content_type: "image/webp".to_owned(),
            size: 10,
            width: Some(4),
            height: Some(3),
            duration_seconds: None,
        }
    });
    let job = &details.jobs[0];
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.outputs, outputs);
    assert_eq!(event_types(&details), ["job.completed", "file.ready"]);
    assert_eq!(details.upload.file.unwrap().media, Some(media(4, 3)));
}

#[tokio::test]
async fn records_what_a_job_without_outputs_learned() {
    let fixture = Fixture::new().await;
    let (outcome, details) = fixture.run_one("make nothing").await;
    assert_eq!(outcome, Ok("completed"));
    let job = &details.jobs[0];
    assert_eq!((job.status, &*job.outputs), (JobStatus::Completed, &[][..]));
    assert_eq!(event_types(&details), ["job.completed", "file.ready"]);
    assert_eq!(details.upload.file.unwrap().media, Some(media(4, 3)));
    assert_eq!(fixture.files.files().len(), 1, "only the file itself");
}

#[tokio::test]
async fn stores_a_playlist_after_the_files_it_names_and_does_not_list_segments() {
    let keys = |names: &[&str]| -> Vec<_> {
        let keys = names.iter();
        keys.map(|name| format!("cat.png.outputs/web/{name}"))
            .collect()
    };
    let fixture = Fixture::new().await;
    // The first file of each stage becomes the last one.
    let waits = [["/1.m4s", "/2.m4s"], ["/360.m3u8", "/720.m3u8"]];
    fixture.files.waits.lock().unwrap().extend(waits);
    let (_, details) = fixture.run_one("stream").await;
    let outputs = details.jobs[0].outputs.iter();
    assert_eq!(
        outputs.map(|output| output.key.clone()).collect::<Vec<_>>(),
        keys(&["360.m3u8", "720.m3u8", "master.m3u8"])
    );
    assert_eq!(
        // Without the file of the upload.
        fixture.files.order()[1..],
        keys(&["2.m4s", "1.m4s", "720.m3u8", "360.m3u8", "master.m3u8"])
    );

    let fixture = Fixture::new().await;
    let (outcome, _) = fixture.run_one("stream without its end").await;
    assert_eq!(outcome, Err("retried"));
    let stored = fixture.files.order();
    assert!(
        !stored.iter().any(|key| key.ends_with("m3u8")),
        "{stored:?}"
    );
}

#[tokio::test]
async fn fails_at_once_because_of_the_file() {
    let fixture = Fixture::new().await;
    let (outcome, details) = fixture.run_one("be invalid").await;
    assert_eq!(outcome, Err("failed"));
    let job = &details.jobs[0];
    assert_eq!((job.status, job.attempts), (JobStatus::Failed, 1));
    assert_eq!(job.error.as_ref().unwrap().code, "invalid_file");
    assert_eq!(event_types(&details), ["job.failed", "file.ready"]);
    assert_eq!(fixture.files.files().len(), 1, "only the file itself");
}

#[tokio::test]
async fn fails_when_the_file_was_deleted() {
    let fixture = Fixture::new().await;
    let id = fixture.queue("photos", "cat.png", "succeed").await;
    let (lease, mut job) = fixture.take().await;
    job.upload.key = "deleted.png".to_owned();
    assert_eq!(fixture.runner().run(lease, job).await, Err("failed"));
    let error = fixture.read(&id).await.jobs[0].error.clone();
    assert_eq!(error.unwrap().code, "file_changed");
}

#[tokio::test]
async fn counts_the_attempt_when_ffmpeg_fails() {
    for instruction in ["fail", "link to a secret"] {
        let fixture = Fixture::new().await;
        let (outcome, details) = fixture.run_one(instruction).await;
        assert_eq!(outcome, Err("retried"), "{instruction}");
        let job = &details.jobs[0];
        assert_eq!((job.status, job.attempts), (JobStatus::Pending, 1));
        assert!(details.events.is_empty());
        assert_eq!(fixture.files.files().len(), 1, "{instruction}");
    }
}

#[tokio::test]
async fn gives_the_attempt_back_when_the_environment_fails() {
    let assert_postponed = |(outcome, details): (Outcome, UploadDetails)| {
        assert_eq!(outcome, Err("postponed"));
        let job = &details.jobs[0];
        assert_eq!((job.status, job.attempts), (JobStatus::Pending, 0));
        assert!(details.events.is_empty());
    };
    let fixture = Fixture::new().await;
    assert_postponed(fixture.run_one("be missing").await);

    let fixture = Fixture::new().await;
    fixture.files.fails.store(true, Ordering::Relaxed);
    assert_postponed(fixture.run_one("succeed").await);
}

#[tokio::test]
async fn leaves_a_job_of_a_newer_version_to_a_newer_node() {
    let fixture = Fixture::new().await;
    fixture.queue("photos", "cat.png", "succeed").await;
    let (lease, mut job) = fixture.take().await;
    job.spec = None;
    assert_eq!(fixture.runner().run(lease, job).await, Err("postponed"));
}

#[tokio::test]
async fn does_not_run_a_job_that_was_interrupted_too_often() {
    let fixture = Fixture::new().await;
    let id = fixture.queue("photos", "cat.png", "crash the node").await;
    for _ in 0..MAX_ATTEMPTS {
        let crashed = fixture
            .store
            .take_jobs("photos", JobClass::Image, 1, Duration::ZERO);
        assert_eq!(crashed.await.unwrap().len(), 1);
    }
    let (lease, job) = fixture.take().await;
    assert_eq!(fixture.runner().run(lease, job).await, Err("failed"));
    let job = &fixture.read(&id).await.jobs[0];
    assert_eq!(job.error.as_ref().unwrap().code, "interrupted");
    assert_eq!(job.attempts, MAX_ATTEMPTS, "ending it is not an attempt");
}

#[tokio::test]
async fn drops_a_job_whose_lease_was_lost() {
    let fixture = Fixture::new().await;
    let id = fixture.queue("photos", "cat.png", "wait").await;
    let (lease, job) = fixture.take().await;
    let mut runner = fixture.runner();
    runner.keeper.duration = Duration::from_millis(300);
    let slots = Arc::clone(&runner.slots);
    let running = tokio::spawn(runner.run(lease.clone(), job));
    fixture.wait_for_running(1).await;
    assert_eq!(slots.available_permits(), 0);

    fixture.store.release_lease(&lease).await.unwrap();
    assert_eq!(running.await.unwrap(), Err("interrupted"));
    assert_eq!(slots.available_permits(), 1);
    assert!(fixture.job_directories().is_empty());
    let (_, job) = fixture.take().await;
    assert_eq!(job.attempts, 1);
    assert!(fixture.read(&id).await.events.is_empty());
}

#[tokio::test]
async fn records_nothing_after_another_node_took_the_job() {
    let fixture = Fixture::new().await;
    let id = fixture.queue("photos", "cat.png", "succeed").await;
    let (lease, job) = fixture.take().await;
    fixture.store.release_lease(&lease).await.unwrap();
    let (_other_lease, _) = fixture.take().await;
    assert_eq!(fixture.runner().run(lease, job).await, Err("unrecorded"));
    let details = fixture.read(&id).await;
    assert_eq!(details.jobs[0].status, JobStatus::Pending);
    assert!(details.events.is_empty());
}

#[tokio::test]
async fn finishes_a_running_job_after_the_stop() {
    let fixture = Fixture::new().await;
    let id = fixture.queue("photos", "cat.png", "wait").await;
    let node = fixture.start(fixture.photos(), 1);
    let running = fixture.wait_for_running(1).await;
    fixture.shutdown.stop.cancel();
    let late = fixture.queue("photos", "late.png", "succeed").await;
    std::fs::write(running[0].join(FINISH), "").unwrap();

    node.await.unwrap();
    let job = &fixture.read(&id).await.jobs[0];
    assert_eq!(job.status, JobStatus::Completed);
    let job = &fixture.read(&late).await.jobs[0];
    assert_eq!((job.status, job.attempts), (JobStatus::Pending, 0));
}

#[tokio::test]
async fn hands_running_and_waiting_jobs_back_at_the_abort() {
    let fixture = Fixture::new().await;
    let mut ids = Vec::new();
    for key in ["a.png", "b.png"] {
        ids.push(fixture.queue("photos", key, "wait").await);
    }
    let node = fixture.start(fixture.photos(), 1);
    fixture.wait_for_running(1).await;
    fixture.shutdown.stop.cancel();
    sleep(Duration::from_millis(50)).await;
    assert!(!node.is_finished());

    fixture.shutdown.abort.cancel();
    node.await.unwrap();
    let left = std::fs::read_dir(fixture.temp.path()).unwrap().count();
    assert_eq!(left, 0, "the node deletes its directory");
    for _ in ids {
        let (_, job) = fixture.take().await;
        assert_eq!(job.attempts, 1, "the interrupted attempt does not count");
    }
}

#[tokio::test]
async fn shares_the_slots_between_buckets() {
    let fixture = Fixture::new().await;
    let mut ids = Vec::new();
    for (bucket, key) in [("photos", "a.png"), ("photos", "b.png"), ("scans", "c.png")] {
        ids.push(fixture.queue(bucket, key, "wait").await);
    }
    let mut buckets = fixture.photos();
    buckets.insert("scans".to_owned(), Arc::clone(&fixture.bucket));
    fixture.start(buckets, 2);
    for remaining in [2, 2, 1] {
        let running = fixture.wait_for_running(remaining).await;
        // Time for another one to start by mistake.
        sleep(Duration::from_millis(50)).await;
        let running_later = fixture.wait_for_running(remaining).await;
        assert_eq!(running_later.len(), running.len());
        std::fs::write(running[0].join(FINISH), "").unwrap();
        while running[0].exists() {
            sleep(Duration::from_millis(5)).await;
        }
    }
    for id in ids {
        assert_eq!(fixture.wait_for_end(&id).await.status, JobStatus::Completed);
    }
    fixture.shutdown.stop.cancel();
}

#[tokio::test]
async fn a_bucket_that_hangs_does_not_delay_another() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = url_of(&silent);
    let config = bucket_config(Provider::Garage, &endpoint);
    let hanging = Bucket::new(config, reqwest::Client::new());
    let fixture = Fixture::new().await;
    for number in 0..PLACES_PER_SLOT * 2 {
        let key = format!("{number}.png");
        fixture.queue("scans", &key, "succeed").await;
    }
    let mut buckets = fixture.photos();
    buckets.insert("scans".to_owned(), Arc::new(hanging));
    fixture.start(buckets, 1);
    for _ in 0..PLACES_PER_SLOT {
        silent.accept().await.unwrap();
    }

    let id = fixture.queue("photos", "cat.png", "succeed").await;
    assert_eq!(fixture.wait_for_end(&id).await.status, JobStatus::Completed);
    fixture.shutdown.stop.cancel();
    fixture.shutdown.abort.cancel();
}
