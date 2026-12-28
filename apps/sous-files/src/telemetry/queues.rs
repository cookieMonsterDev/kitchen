//! Measures the work that waits in the database. See "Telemetry" in the design decisions.

#[cfg(test)]
mod tests;

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use opentelemetry::{KeyValue, metrics::Meter};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    model::{DeliveryScope, JobClass},
    store::{QueueState, Store, StoreError, Worker},
};

/// Half the default time between two exports.
const READ_INTERVAL: Duration = Duration::from_secs(30);

pub struct QueueMetrics {
    store: Store,
    workers: Vec<Worker>,
    last: LastReading,
    is_failure_logged: bool,
}

/// Nothing is exported while it is `None`: before the first reading, after one that failed, and when
/// the node stops.
#[derive(Clone, Default)]
struct LastReading(Arc<Mutex<Option<Reading>>>);

struct Reading {
    /// With the attributes of each queue.
    queues: Vec<(Vec<KeyValue>, QueueState)>,
    pending_events: u64,
}

impl LastReading {
    fn lock(&self) -> MutexGuard<'_, Option<Reading>> {
        self.0.lock().expect("no panic while locked")
    }
}

impl QueueMetrics {
    pub fn new<'a>(
        meter: &Meter,
        store: Store,
        buckets: impl Iterator<Item = &'a String>,
        deliveries: DeliveryScope,
    ) -> Self {
        let last = LastReading::default();
        let queue_gauge = |name, unit, description, value: fn(&QueueState) -> u64| {
            let last = last.clone();
            meter
                .u64_observable_gauge(name)
                .with_unit(unit)
                .with_description(description)
                .with_callback(move |gauge| {
                    for (attributes, state) in last.lock().iter().flat_map(|last| &last.queues) {
                        gauge.observe(value(state), attributes);
                    }
                })
                .build();
        };
        queue_gauge(
            "sous_files.queue.size",
            "{item}",
            "Work that is due, but that no node has taken yet",
            |state| state.size,
        );
        queue_gauge(
            "sous_files.queue.oldest.age",
            "s",
            "How long the oldest of this work has been due",
            |state| state.oldest_age.as_secs(),
        );
        let events = last.clone();
        meter
            .u64_observable_gauge("sous_files.event.pending")
            .with_unit("{event}")
            .with_description("Events that are not delivered yet")
            .with_callback(move |gauge| {
                if let Some(last) = &*events.lock() {
                    gauge.observe(last.pending_events, &[]);
                }
            })
            .build();
        Self {
            store,
            workers: workers_of(buckets, deliveries),
            last,
            is_failure_logged: false,
        }
    }

    /// Reads the numbers again and again until `stop`.
    pub async fn run(mut self, stop: CancellationToken) {
        let reading = async {
            loop {
                self.update().await;
                sleep(READ_INTERVAL).await;
            }
        };
        tokio::select! {
            () = stop.cancelled() => {}
            () = reading => {}
        }
        // The shutdown can take minutes, and the queues change meanwhile.
        *self.last.lock() = None;
    }

    async fn update(&mut self) {
        let reading = self.read().await;
        // During an outage of the database, each reading fails.
        if let Err(error) = &reading
            && !self.is_failure_logged
        {
            warn!(%error, "cannot measure the waiting work");
        }
        self.is_failure_logged = reading.is_err();
        *self.last.lock() = reading.ok();
    }

    async fn read(&self) -> Result<Reading, StoreError> {
        let mut queues = Vec::with_capacity(self.workers.len());
        for worker in &self.workers {
            let state = self.store.queue_state(worker).await?;
            queues.push((attributes_of(worker), state));
        }
        Ok(Reading {
            queues,
            pending_events: self.store.pending_events().await?,
        })
    }
}

/// The workers of all nodes with these buckets, whatever their roles. The deliveries of all webhooks
/// are one queue.
fn workers_of<'a>(
    buckets: impl Iterator<Item = &'a String>,
    deliveries: DeliveryScope,
) -> Vec<Worker> {
    let of_bucket = |bucket: &String| {
        let jobs = |class| Worker::Jobs {
            bucket: bucket.clone(),
            class,
        };
        [
            Worker::Checks {
                bucket: bucket.clone(),
            },
            jobs(JobClass::Image),
            jobs(JobClass::Video),
            Worker::Deletions {
                bucket: bucket.clone(),
            },
        ]
    };
    let mut workers: Vec<_> = buckets.flat_map(of_bucket).collect();
    workers.push(Worker::Deliveries(deliveries));
    workers
}

fn attributes_of(worker: &Worker) -> Vec<KeyValue> {
    let (name, attributes, _) = worker.queue();
    let attributes = attributes.into_iter();
    let attributes = attributes.map(|(key, value)| KeyValue::new(key, value.to_owned()));
    [KeyValue::new("queue", name)]
        .into_iter()
        .chain(attributes)
        .collect()
}
