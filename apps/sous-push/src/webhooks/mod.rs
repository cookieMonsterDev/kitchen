//! Tells the backends what happened, in batches. The stored text of a batch has the exact bytes of
//! every try.

mod endpoint;
mod handoff;
mod payload;
mod retry;
mod table;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod worker;

use std::{
    collections::HashMap,
    fmt::{self, Debug, Formatter},
    sync::Arc,
};

use bytes::Bytes;
use futures_util::future::{BoxFuture, join_all};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

use self::{
    endpoint::Endpoint,
    handoff::CAPACITY,
    table::Table,
    worker::{Shared, Worker},
};
use crate::{
    config::WebhookConfig,
    model::{EventBatchId, Lane, Millis},
    outage::OutageLog,
    shutdown::Shutdown,
    store::StoreError,
    telemetry::Metrics,
};

pub use handoff::{EventReceiver, EventSender, handoff};
#[allow(unused_imports)]
pub use payload::{
    AlertEvent, CampaignEventCounts, CampaignProgressEvent, CampaignStateEvent, DelayedEvent,
    Event, EventBuilder, EventFilter, EventKind, FallbackEvent, MessageEnded, OpenedEvent,
    RemovedEvent, batches,
};

/// Several events for one webhook, which are sent in one request.
#[derive(Clone, PartialEq, Eq)]
pub struct EventBatch {
    /// Also the `webhook-id`.
    pub id: EventBatchId,
    pub webhook: Arc<str>,
    pub lane: Lane,
    /// How many requests had it, with the one that is due.
    pub tries: u32,
    /// The number of events.
    pub count: u32,
    pub body: Bytes,
}

/// Without the body, which names users.
impl Debug for EventBatch {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let mut fields = formatter.debug_struct("EventBatch");
        fields.field("id", &self.id).field("webhook", &self.webhook);
        fields.field("lane", &self.lane).field("tries", &self.tries);
        fields.field("count", &self.count).finish_non_exhaustive()
    }
}

/// What became of a batch that this node held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventsEnded {
    pub id: EventBatchId,
    pub end: EventsEnd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventsEnd {
    /// The receiver has it, so it is deleted.
    Delivered,
    /// It is tried again. The error is for `GET /v1/event-batches`, and has no text of the receiver.
    Later { due_at: Millis, error: Box<str> },
    /// It is not tried again, unless somebody asks for it.
    Failed { error: Box<str> },
    /// It was not sent, because the node stops or has no room for it. It is due at once, and this does
    /// not count as a try.
    GivenBack,
}

/// Where batches wait. The store implements it, and tests replace it.
pub trait EventQueue: Send + Sync + 'static {
    /// Takes batches that are due, urgent ones first.
    fn take_events<'a>(
        &'a self,
        webhook: &'a str,
        limit: u32,
    ) -> BoxFuture<'a, Result<Vec<EventBatch>, StoreError>>;

    fn end_events(&self, ended: Vec<EventsEnded>) -> BoxFuture<'_, Result<(), StoreError>>;
}

/// Sends the batches of all webhooks: those that the recorder hands over, and those that are due in the
/// table.
pub struct Webhooks {
    queue: Arc<dyn EventQueue>,
    webhooks: Vec<WebhookConfig>,
    client: reqwest::Client,
    metrics: Metrics,
    database_outages: Arc<OutageLog>,
}

impl Webhooks {
    pub fn new(
        queue: Arc<dyn EventQueue>,
        webhooks: Vec<WebhookConfig>,
        client: reqwest::Client,
        metrics: Metrics,
        database_outages: Arc<OutageLog>,
    ) -> Self {
        Self {
            queue,
            webhooks,
            client,
            metrics,
            database_outages,
        }
    }

    /// Runs until `shutdown.stop`. Then it gives back what it has not sent, and ends when the open
    /// requests have an answer or at `shutdown.abort`.
    pub async fn run(self, batches: EventReceiver, shutdown: Shutdown) {
        let table = Table::new(self.queue, self.database_outages);
        let (ended, all_ended) = unbounded_channel();
        let recording = table.clone().record(all_ended, shutdown.abort.clone());
        let shared = Shared {
            table,
            ended,
            memory: batches.memory.clone(),
            capacity: CAPACITY / self.webhooks.len().max(1),
            metrics: self.metrics.clone(),
        };
        let mut inboxes = HashMap::new();
        let mut workers = Vec::new();
        for config in self.webhooks {
            let webhook = Arc::clone(&config.name);
            let (inbox, handed_over) = unbounded_channel();
            inboxes.insert(Arc::clone(&webhook), inbox);
            let endpoint = Endpoint::new(config, self.client.clone(), self.metrics.clone());
            let endpoint = Arc::new(endpoint);
            let abort = shutdown.abort.clone();
            let send = move |batch| {
                let (endpoint, abort) = (Arc::clone(&endpoint), abort.clone());
                async move { endpoint.send(&batch, &abort).await }
            };
            let worker = Worker::new(webhook, send, shared.clone());
            workers.push(worker.run(handed_over, shutdown.stop.clone()));
        }
        // The recording ends with the last worker.
        drop(shared);
        let handing_over = distribute(batches, inboxes, shutdown.stop);
        tokio::join!(handing_over, join_all(workers), recording);
    }
}

/// Hands each batch to the worker of its webhook, until `stop`.
async fn distribute(
    mut batches: EventReceiver,
    inboxes: HashMap<Arc<str>, UnboundedSender<EventBatch>>,
    stop: CancellationToken,
) {
    let hand_over = |batch: EventBatch| {
        // Events are built only for configured webhooks, and each of them has a worker.
        if let Some(inbox) = inboxes.get(&batch.webhook) {
            let _ = inbox.send(batch);
        }
    };
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            Some(batch) = batches.receive() => hand_over(batch),
        }
    }
    batches.close();
    while let Some(batch) = batches.receive().await {
        hand_over(batch);
    }
}
