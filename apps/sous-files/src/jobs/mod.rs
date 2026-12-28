//! Runs the jobs of completed uploads.

mod decision;
#[cfg(test)]
mod tests;
mod workspace;

use std::{collections::BTreeMap, path::Path, sync::Arc};

use futures_util::{
    StreamExt, TryStreamExt,
    future::{BoxFuture, join_all},
    stream,
};
use jiff::Timestamp;
use tokio::{fs, sync::Semaphore, task::spawn_blocking};
use tracing::{field, info, warn};

use crate::{
    config::ProcessingSettings,
    media::{self, InputFormat, MediaError, Product, Source, Stage},
    model::{JobClass, MAX_ATTEMPTS, Media, Output},
    recipes::JobSpec,
    storage::{Bucket, Buckets},
    store::{JobWork, Lease, Leased, Store, Worker},
    telemetry::{Outcome, Telemetry, Work},
    webhooks::job_events,
    worker::{self, LeaseKeeper, Shutdown},
};
use decision::{Decision, Failure, decide};

pub use workspace::Workspace;

/// Jobs of one bucket and class that a node runs at the same time, for each one that may run
/// ffmpeg. The others can transfer files meanwhile. Every bucket has its own places, so that
/// one that hangs does not delay the others.
const PLACES_PER_SLOT: usize = 2;

/// Products that a job stores at the same time.
const PRODUCTS_AT_ONCE: usize = 8;

/// Files that jobs may have open for transfers when all of them store products: each product
/// needs its file and a connection.
pub fn open_files(settings: &ProcessingSettings, buckets: usize) -> usize {
    let classes = [settings.image, settings.video];
    let slots: usize = classes
        .map(|class| class.concurrency.get() as usize)
        .iter()
        .sum();
    buckets * slots * PLACES_PER_SLOT * PRODUCTS_AT_ONCE * 2
}

/// Runs due jobs until the shutdown.
pub async fn run(
    keeper: LeaseKeeper,
    buckets: Arc<Buckets>,
    settings: ProcessingSettings,
    workspace: Workspace,
    telemetry: Telemetry,
    shutdown: Shutdown,
) {
    run_with(
        process, keeper, buckets, settings, workspace, telemetry, shutdown,
    )
    .await;
}

/// What ffmpeg needs to know about a job.
struct Conversion<'a> {
    spec: &'a JobSpec,
    source: Source<'a>,
    /// Set as soon as the file has been examined.
    media: &'a mut Option<Media>,
}

/// Runs ffmpeg. The tests replace this step.
type Process = fn(Conversion<'_>) -> BoxFuture<'_, Result<Vec<Stage>, MediaError>>;

fn process(conversion: Conversion<'_>) -> BoxFuture<'_, Result<Vec<Stage>, MediaError>> {
    Box::pin(async move {
        let contents = media::examine(conversion.source).await?;
        *conversion.media = Some(contents.media());
        media::produce(conversion.spec, conversion.source, &contents).await
    })
}

async fn run_with(
    process: Process,
    keeper: LeaseKeeper,
    buckets: Arc<Buckets>,
    settings: ProcessingSettings,
    workspace: Workspace,
    telemetry: Telemetry,
    shutdown: Shutdown,
) {
    let workspace = Arc::new(workspace);
    let mut loops = Vec::new();
    for (class, concurrency) in [
        (JobClass::Image, settings.image.concurrency),
        (JobClass::Video, settings.video.concurrency),
    ] {
        let concurrency = concurrency.get() as usize;
        let slots = Arc::new(Semaphore::new(concurrency));
        for (alias, bucket) in buckets.iter() {
            let runner = Runner {
                keeper: keeper.clone(),
                bucket: Arc::clone(bucket),
                workspace: Arc::clone(&workspace),
                slots: Arc::clone(&slots),
                settings: settings.clone(),
                process,
            };
            let (keeper, alias, telemetry) = (keeper.clone(), alias.clone(), telemetry.clone());
            loops.push(worker::run(
                "jobs",
                concurrency * PLACES_PER_SLOT,
                keeper.store.wanted(Worker::Jobs {
                    bucket: alias.clone(),
                    class,
                }),
                Arc::clone(&keeper.outage_log),
                shutdown.clone(),
                async move |limit| {
                    let store = &keeper.store;
                    store.take_jobs(&alias, class, limit, keeper.duration).await
                },
                move |Leased { lease, item }: Leased<JobWork>| {
                    let kind = item.kind.clone();
                    let traceparent = item.upload.traceparent.clone();
                    let job = runner.clone().run(lease, item);
                    telemetry
                        .clone()
                        .record_work(Work::Job { kind }, traceparent, job)
                },
            ));
        }
    }
    join_all(loops).await;
}

/// Carries the taken jobs of one bucket and class to their end.
#[derive(Clone)]
struct Runner {
    keeper: LeaseKeeper,
    bucket: Arc<Bucket>,
    workspace: Arc<Workspace>,
    /// Held while ffmpeg runs. The runners of all buckets share them.
    slots: Arc<Semaphore>,
    settings: ProcessingSettings,
    process: Process,
}

impl Runner {
    async fn run(self, lease: Lease, job: JobWork) -> Outcome {
        let mut media = None;
        let result = if job.attempts > MAX_ATTEMPTS {
            Err(Failure::interrupted())
        } else {
            self.attempt(&lease, &job, &mut media)
                .await
                .ok_or("interrupted")?
        };
        let decision = decide(result, job.attempts, job.blocked_since, Timestamp::now());
        record(&self.keeper.store, &lease, &job, media, decision).await
    }

    /// Returns `None` when the attempt was given up.
    async fn attempt(
        &self,
        lease: &Lease,
        job: &JobWork,
        media: &mut Option<Media>,
    ) -> Option<Result<Vec<Output>, Failure>> {
        let directory = match self.workspace.job_directory() {
            Ok(directory) => directory,
            Err(error) => return Some(Err(error.into())),
        };
        let attempt = self.make_outputs(job, directory.path(), media);
        // Giving up drops the attempt, and with it a running process.
        let result = self.keeper.hold(lease, attempt).await;
        // On a thread of its own, because a hijacked ffmpeg can leave very many files.
        let deleted = spawn_blocking(|| directory.close()).await;
        if let Ok(Err(error)) = deleted {
            warn!(job_id = job.id, %error, "cannot delete temporary files");
        }
        result
    }

    async fn make_outputs(
        &self,
        job: &JobWork,
        directory: &Path,
        media: &mut Option<Media>,
    ) -> Result<Vec<Output>, Failure> {
        let format = InputFormat::of(&job.upload.content_type);
        let (Some(spec), Some(format), Some(file)) = (&job.spec, format, &job.upload.file) else {
            let reason = "it was created by a newer version";
            return Err(Failure::Environment(reason.to_owned()));
        };
        let input = directory.join(media::INPUT);
        let output = directory.join(media::OUTPUT);
        fs::create_dir(&output).await?;
        self.bucket.download(&job.upload.key, file, &input).await?;

        let slot = self.slots.acquire().await;
        let slot = slot.expect("the semaphore is never closed");
        let conversion = Conversion {
            spec,
            source: Source {
                directory,
                format,
                limits: self.settings.limits(spec, format),
            },
            media,
        };
        let stages = (self.process)(conversion).await;
        drop(slot);

        let mut outputs = Vec::new();
        for stage in stages? {
            outputs.extend(self.store_stage(job, stage, &output).await?);
        }
        Ok(outputs)
    }

    /// Returns the outputs in the order of their products.
    async fn store_stage(
        &self,
        job: &JobWork,
        stage: Stage,
        directory: &Path,
    ) -> Result<Vec<Output>, Failure> {
        let stores = stage.into_iter().enumerate().map(async |(index, product)| {
            let output = self.store_product(job, product, directory).await?;
            Ok::<_, Failure>((index, output))
        });
        // One slow product must not keep the others waiting, as it would with `buffered`.
        let stored: BTreeMap<_, _> = stream::iter(stores)
            .buffer_unordered(PRODUCTS_AT_ONCE)
            .try_collect()
            .await?;
        Ok(stored.into_values().flatten().collect())
    }

    /// Returns `None` for a product that is not listed.
    async fn store_product(
        &self,
        job: &JobWork,
        product: Product,
        directory: &Path,
    ) -> Result<Option<Output>, Failure> {
        let Product {
            name,
            content_type,
            media,
        } = product;
        let file = media::open_made_file(&directory.join(&name))?;
        let key = format!("{}{}/{name}", job.upload.outputs_prefix(), job.name);
        let file = fs::File::from_std(file);
        let size = self.bucket.store(&key, content_type, file).await?;
        Ok(media.map(|media| Output {
            key,
            content_type: content_type.to_owned(),
            size,
            width: media.width,
            height: media.height,
            duration_seconds: media.duration_seconds,
        }))
    }
}

/// Records the decision about an attempt, unless the lease on the job was lost.
async fn record(
    store: &Store,
    lease: &Lease,
    job: &JobWork,
    media: Option<Media>,
    decision: Decision,
) -> Outcome {
    let is_postponed = matches!(decision, Decision::Postpone { .. });
    let (outcome, problem, next_attempt_at, recorded) = match decision {
        Decision::Finish(result) => {
            let (outcome, problem) = match &result {
                Ok(_) => (Ok("completed"), None),
                Err(error) => (
                    Err("failed"),
                    Some(format!("{}: {}", error.code, error.message)),
                ),
            };
            let recorded = store.finish_job(lease, result, media, job_events).await;
            (outcome, problem, None, recorded)
        }
        Decision::Retry { at, reason } => {
            let recorded = store.postpone_job(lease, at, true).await;
            (Err("retried"), Some(reason), Some(at), recorded)
        }
        Decision::Postpone { at, reason } => {
            let recorded = store.postpone_job(lease, at, false).await;
            (Err("postponed"), Some(reason), Some(at), recorded)
        }
    };
    let (Ok(word) | Err(word)) = outcome;
    let next_attempt_at = next_attempt_at.map(field::display);
    match recorded {
        Ok(true) if is_postponed => {
            warn!(
                job_id = job.id,
                upload_id = job.upload.id,
                name = job.name,
                kind = job.kind,
                attempts = job.attempts,
                outcome = word,
                error = problem,
                next_attempt_at,
                "cannot run a job now"
            );
            return outcome;
        }
        Ok(true) => {
            info!(
                job_id = job.id,
                upload_id = job.upload.id,
                name = job.name,
                kind = job.kind,
                attempts = job.attempts,
                outcome = word,
                error = problem,
                next_attempt_at,
                "ran a job"
            );
            return outcome;
        }
        Ok(false) => warn!(job_id = job.id, "dropped the result of a lost job"),
        // The job becomes due again when the lease ends.
        Err(error) => warn!(job_id = job.id, %error, "cannot record the result of a job"),
    }
    Err("unrecorded")
}
