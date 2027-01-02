//! Durable state in a SQLite file, for one node, or in PostgreSQL, for several.
//!
//! No statement works on a single message: each has the rows of a whole batch as one JSON text.

mod engine;
mod lease;
mod row;
mod rows;
mod sql;
mod writer;

// The way of a message.
mod accept;
mod finish;
mod idempotency;
mod load;
mod nodes;
mod record;
mod stop;
mod take;
mod unclaimed;
mod unreadable;

// Records, which the API and background work read and change.
mod activities;
mod alerts;
mod audience;
mod campaigns;
mod chores;
mod clears;
mod confirm;
mod counters;
mod devices;
mod erasure;
mod events;
mod fallback;
mod import;
mod messages;
mod segments;
mod socket;
mod subscriptions;
mod templates;
mod tracking;
mod users;

#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use sqlx::{Any, AnyConnection, AnyPool, migrate::MigrateError, pool::PoolConnection};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    config::DatabaseConfig,
    model::{Lane, Millis, NodeId},
    outage::OutageLog,
    telemetry::Metrics,
    webhooks::EventBuilder,
};
use accept::Accepts;
use engine::Engine;
use sql::Sql;
use unclaimed::Unclaimed;
use writer::Writer;

pub use accept::{Accepted, NewMessage};
pub use activities::{ActivityChannel, ActivityToken, AskedActivity, GoneActivityToken};
pub use alerts::{Alert, AlertRecord};
pub use audience::{Audience, AudiencePreview};
#[allow(unused_imports)]
pub use audience::{Key as AudienceKey, Page as AudiencePage, PageOf};
#[allow(unused_imports)]
pub use campaigns::{
    CampaignChange, CampaignCounts, CampaignPage, CampaignPartRecord, CampaignRecord,
    CampaignWhyRecord, CreatedCampaign, DuePart, FeedBatch, FeedOutcome, FeedPart, NewCampaign,
    PartState, RunningCampaign, WhyDevice,
};
pub use chores::{Chore, ChoreGuard};
pub use clears::{ReadOutcome, ReadReport, ShownAgain, WhatWasRead};
pub use confirm::{CONFIRM_TTL_MS, ConfirmOutcome, generate_code as generate_confirm_code};
pub use counters::{Counter, CounterAsk, LoadedCounters};
pub use devices::{DeviceRecord, GoneDevice, GoneOutcome, Registered, Registration};
pub use events::{EventBatchFilter, EventBatchRecord, EventBatchState};
pub use idempotency::IdempotencyKey;
pub use import::{ImportOutcome, NewImport};
pub use lease::Lease;
pub use load::{Asked, HandledBefore};
pub use messages::{
    DeliveryCursor, DeliveryRecord, MessageFilter, MessageSummary, Page, WhyRecord,
};
pub use record::{DueWait, Finished, NewWait, Partial, Recorded, Results};
pub use segments::SegmentRecord;
pub use stop::{Cancelled, Obsolete};
#[allow(unused_imports)]
pub use subscriptions::{SubscriptionCounts, SubscriptionRecord};
pub use take::{Held, NextDue};
pub use templates::TemplateRecord;
pub use tracking::TrackingReport;
pub use unreadable::Stuck;
pub use users::{LoadedUsers, STATUS_LIFE, Status as UserStatus, UserRow};
pub use writer::Queue;

/// Time for a read, or for a transaction that writes, with the wait for its turn. When the network
/// or the server of a database fails, no answer may ever come.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// A write that fails has stored nothing and never will, except for [`Self::Unconfirmed`].
#[derive(Clone, Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the database failed: {0}")]
    Database(Arc<sqlx::Error>),
    #[error("too many writes are waiting")]
    Busy,
    /// The commit failed or got no answer, so the write may be stored.
    #[error("the database may have stored a write: {0}")]
    Unconfirmed(Arc<sqlx::Error>),
    /// The database works, but it can never do this, because of the data or of a wrong statement.
    #[error("the database cannot do this: {0}")]
    Refused(Arc<sqlx::Error>),
    /// The database is there, but a statement takes too long for so much data.
    #[error("a statement is too slow for so much at once")]
    TooSlow,
    /// The write has a mistake that its data brings to light. It would panic each time.
    #[error("sous-push made a mistake while it wrote to the database")]
    Panicked,
    #[error("cannot migrate the schema: {0}")]
    Migration(Arc<MigrateError>),
    /// Another node could take over the work of this one while it still sends.
    #[error("the clocks of this node and of the database differ by {0} ms")]
    Clock(Millis),
}

impl StoreError {
    /// Whether the same call can never succeed. With less data, it may.
    pub fn is_hopeless(&self) -> bool {
        matches!(self, Self::Refused(_) | Self::TooSlow | Self::Panicked)
    }

    fn is_closed(&self) -> bool {
        matches!(self, Self::Database(error) if matches!(**error, sqlx::Error::PoolClosed))
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(Arc::new(error))
    }
}

impl From<MigrateError> for StoreError {
    fn from(error: MigrateError) -> Self {
        Self::Migration(Arc::new(error))
    }
}

/// What a store needs besides its database.
#[derive(Clone)]
pub struct StoreOptions {
    pub lease_duration: Duration,
    /// Events are stored in the transaction of what they tell.
    pub events: EventBuilder,
    pub metrics: Metrics,
}

/// Every method is one read, or a part of one transaction that writes.
#[derive(Clone)]
pub struct Store {
    engine: Engine,
    readers: AnyPool,
    urgent_loader: AnyPool,
    loader: AnyPool,
    writer: Writer,
    accepts: Arc<Accepts>,
    tracking: Arc<tracking::TrackingBatcher>,
    pending_tracking: Arc<tracking::PendingTracking>,
    unclaimed: Unclaimed,
    lease: Lease,
    events: EventBuilder,
    metrics: Metrics,
}

impl Store {
    /// Opens the database, applies pending migrations and joins the nodes. A missing SQLite file is
    /// created.
    pub async fn open(
        database: &DatabaseConfig,
        options: StoreOptions,
    ) -> Result<Self, StoreError> {
        sqlx::any::install_default_drivers();
        let (engine, connect_options) = Engine::of(database)?;
        engine.prepare(&connect_options).await?;
        let writer = Writer::start(engine, connect_options.clone(), &options.metrics).await?;
        let lease = nodes::join(&writer, options.lease_duration).await?;
        Ok(Self {
            engine,
            readers: engine.readers(connect_options.clone()).await?,
            urgent_loader: engine.loader(connect_options.clone()).await?,
            loader: engine.loader(connect_options).await?,
            accepts: Arc::new(Accepts::new(engine)),
            tracking: Arc::new(tracking::TrackingBatcher::new(
                engine,
                options.events.clone(),
            )),
            pending_tracking: Arc::default(),
            unclaimed: Unclaimed::default(),
            writer,
            lease,
            events: options.events,
            metrics: options.metrics,
        })
    }

    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    pub fn is_postgres(&self) -> bool {
        self.engine == Engine::Postgres
    }

    /// Fails when the database cannot be read, or when its clock is too different.
    pub async fn ping(&self) -> Result<(), StoreError> {
        self.check_clock()?;
        let query = sqlx::query("SELECT id FROM nodes LIMIT 1");
        self.read(async |connection| query.fetch_optional(connection).await)
            .await?;
        Ok(())
    }

    /// Whether this failure says that nothing can be written now, because the disk is full or the
    /// database only reads.
    pub fn is_full(&self, error: &StoreError) -> bool {
        match error {
            StoreError::Database(error) | StoreError::Unconfirmed(error) => {
                self.engine.is_full(error)
            }
            _ => false,
        }
    }

    /// Runs a read of the API or of background work.
    async fn read<T>(
        &self,
        work: impl AsyncFnOnce(&mut AnyConnection) -> sqlx::Result<T>,
    ) -> Result<T, StoreError> {
        let result = run_on(&mut self.readers.acquire().await?, work).await;
        if let Err(sqlx::Error::Io(_)) = result {
            // What broke this connection has probably broken the idle ones too. Without this, each of
            // them would fail a read after the end of an outage.
            while let Some(connection) = self.readers.try_acquire() {
                drop(connection.detach());
            }
        }
        result.map_err(|error| self.engine.failure(error))
    }

    /// Runs a read of a loader about `count` recipients or messages. When it is too slow for more than one,
    /// that is [`StoreError::TooSlow`]. When it is for one, the database is slow, and the caller waits
    /// for it as for one that is away.
    async fn read_batch<T>(
        &self,
        lane: Lane,
        name: &'static str,
        count: usize,
        work: impl AsyncFnOnce(&mut AnyConnection) -> sqlx::Result<T>,
    ) -> Result<T, StoreError> {
        let mut connection = self.loader(lane).acquire().await?;
        let start = Instant::now();
        let error = match run_on(&mut connection, work).await {
            Ok(found) => return Ok(found),
            Err(error) => error,
        };
        if self.engine.is_too_slow(&error) {
            // The next one makes another plan. SQLite cannot end the statement before its time.
            let _ = timeout(ANSWER_TIMEOUT, connection.close()).await;
            if count > 1 {
                let seconds = start.elapsed().as_secs();
                warn!(
                    name,
                    count, seconds, "a read is too slow, so it is repeated with less at once"
                );
                return Err(StoreError::TooSlow);
            }
        }
        Err(self.engine.failure(error))
    }

    /// The connection for the devices of recipients.
    fn loader(&self, lane: Lane) -> &AnyPool {
        if lane == Lane::Urgent {
            &self.urgent_loader
        } else {
            &self.loader
        }
    }

    /// Runs a write of all `items`. When it is hopeless, it runs again on smaller and smaller parts, so
    /// that one of them does not stop the others. `skip` gives the result of one that fails alone. The
    /// results have the order of the items.
    async fn write_in_parts<T, R, F>(
        &self,
        items: Vec<T>,
        write: impl Fn(Arc<[T]>) -> F,
        skip: impl Fn(&T, &StoreError) -> R,
    ) -> Result<Vec<R>, StoreError>
    where
        T: Clone,
        F: Future<Output = Result<Vec<R>, StoreError>>,
    {
        let mut parts: Vec<Arc<[T]>> = vec![items.into()];
        let mut results = Vec::new();
        while let Some(part) = parts.pop() {
            match write(Arc::clone(&part)).await {
                Ok(more) => results.extend(more),
                Err(error) if error.is_hopeless() => {
                    if part.len() <= 1 {
                        results.extend(part.iter().map(|item| skip(item, &error)));
                        continue;
                    }
                    let (first, second) = part.split_at(part.len() / 2);
                    parts.extend([second.into(), first.into()]);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(results)
    }

    /// Tries a write until it is stored, for what only this node knows. See [`Lease::insist`].
    async fn insist<T, F>(
        &self,
        node: NodeId,
        attempt: impl Fn(bool) -> F,
    ) -> Result<Option<T>, StoreError>
    where
        F: Future<Output = Result<T, StoreError>>,
    {
        let (never, outages) = (CancellationToken::new(), OutageLog::new("a write"));
        self.lease.insist(node, &never, &outages, attempt).await
    }

    fn text(&self, sql: Sql) -> &'static str {
        sql.text(self.engine)
    }

    pub async fn close(&self) {
        self.writer.close().await;
        self.readers.close().await;
        self.urgent_loader.close().await;
        self.loader.close().await;
    }
}

/// Runs `work`. If it takes too long, the connection is given up.
async fn run_on<T>(
    connection: &mut PoolConnection<Any>,
    work: impl AsyncFnOnce(&mut AnyConnection) -> sqlx::Result<T>,
) -> sqlx::Result<T> {
    let result = timeout(ANSWER_TIMEOUT, work(connection)).await;
    result.unwrap_or_else(|_| {
        connection.close_on_drop();
        Err(engine::timed_out())
    })
}
