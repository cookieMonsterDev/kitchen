//! Wakes the workers of this node without waiting for their next poll.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use tokio::sync::Notify;

use super::Store;
use crate::model::{DeliveryScope, JobClass, NewJob};

/// A worker of a node, named by the work that it takes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Worker {
    Checks {
        bucket: String,
    },
    Jobs {
        bucket: String,
        class: JobClass,
    },
    /// The deliveries to one webhook.
    Deliveries(DeliveryScope),
    Deletions {
        bucket: String,
    },
}

pub type Wakers = Arc<Mutex<HashMap<Worker, Arc<Notify>>>>;

pub(super) fn classes(jobs: &[NewJob]) -> HashSet<JobClass> {
    jobs.iter().map(|job| job.class).collect()
}

impl Store {
    /// Notifies its waiters when work for the worker was created or asked for on this node. What the
    /// clock, the end of a lease or another node makes due is left to the next poll.
    pub fn wanted(&self, worker: Worker) -> Arc<Notify> {
        let mut wakers = self.wakers.lock().expect("no panic while locked");
        Arc::clone(wakers.entry(worker).or_default())
    }

    pub(super) fn wake_jobs(&self, bucket: &str, classes: HashSet<JobClass>) {
        for class in classes {
            let bucket = bucket.to_owned();
            self.wake(&Worker::Jobs { bucket, class });
        }
    }

    /// Does nothing when this node runs no such worker, as for a bucket that only other nodes have.
    pub(super) fn wake(&self, worker: &Worker) {
        let wakers = self.wakers.lock().expect("no panic while locked");
        if let Some(wanted) = wakers.get(worker) {
            wanted.notify_waiters();
        }
    }

    /// Wakes the worker for the webhook of this API key.
    pub(super) fn wake_deliveries(&self, api_key_id: &str) {
        let wakers = self.wakers.lock().expect("no panic while locked");
        for (worker, wanted) in wakers.iter() {
            if let Worker::Deliveries(scope) = worker
                && scope.includes(api_key_id)
            {
                wanted.notify_waiters();
            }
        }
    }
}
