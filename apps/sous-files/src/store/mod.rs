//! Durable state in one SQLite file, which the nodes of a machine can share, or in PostgreSQL, for
//! nodes on several machines.

mod deletions;
mod engine;
mod events;
mod imports;
mod jobs;
mod lease;
mod lists;
mod process_requests;
mod pruning;
mod queues;
mod row;
#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;
mod uploads;
mod wake;
mod writer;

use std::{sync::Arc, time::Duration};

use sqlx::{Any, AnyConnection, AnyPool, migrate::MigrateError, pool::PoolConnection};
use tokio::time::timeout;

use crate::config::DatabaseConfig;
use engine::Engine;
use wake::Wakers;
use writer::Writer;

pub use deletions::{DeletedUpload, Deletion, DeletionEnd};
pub use imports::NewImport;
pub use jobs::{JobWork, RetryOutcome};
pub use lease::{Lease, Leased, Queue};
pub use lists::{EventFilter, JobFilter, PageRequest, UploadFilter};
pub use process_requests::{NewProcessRequest, ProcessOutcome};
pub use pruning::{MAX_ROWS, ROUND_INTERVAL, Records};
pub use queues::QueueState;
pub use uploads::{CreateOutcome, MAX_KEYS_OF_FILE, TakenChecks, UploadDetails, WaitingLimits};
pub use wake::Worker;

/// Time for a read, or for a transaction that writes, with the wait for its turn. When the network
/// or the server of a database fails, no answer may ever come.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// A write that goes through the [`Writer`] and fails has stored nothing and never will, except for
/// [`Self::Unconfirmed`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the database failed: {0}")]
    Database(Arc<sqlx::Error>),
    #[error("too many writes are waiting")]
    Busy,
    /// The commit failed or got no answer, so the write may be stored. A look into the database
    /// cannot tell that it is not, because the commit may still arrive.
    #[error("the database may have stored a write: {0}")]
    Unconfirmed(Arc<sqlx::Error>),
    #[error("cannot migrate the schema: {0}")]
    Migration(#[from] MigrateError),
}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(Arc::new(error))
    }
}

#[derive(Clone)]
pub struct Store {
    engine: Engine,
    reader: AnyPool,
    writer: Writer,
    wakers: Wakers,
}

impl Store {
    /// Opens the database and applies pending migrations. A missing SQLite file is created.
    pub async fn open(database: &DatabaseConfig) -> Result<Self, StoreError> {
        sqlx::any::install_default_drivers();
        let (engine, options) = Engine::of(database)?;
        engine.prepare(&options).await?;
        Ok(Self {
            engine,
            writer: Writer::start(engine, engine.writer(options.clone()).await?),
            reader: engine.readers(options).await?,
            wakers: Wakers::default(),
        })
    }

    /// Fails when the database cannot be read.
    pub async fn ping(&self) -> Result<(), StoreError> {
        let query = sqlx::query("SELECT id FROM uploads LIMIT 1");
        self.read(async |connection| query.fetch_optional(connection).await)
            .await?;
        Ok(())
    }

    async fn read<T>(
        &self,
        work: impl AsyncFnOnce(&mut AnyConnection) -> sqlx::Result<T>,
    ) -> Result<T, StoreError> {
        Ok(run_on(&mut self.reader.acquire().await?, work).await?)
    }

    pub async fn close(&self) {
        self.reader.close().await;
        self.writer.close().await;
    }
}

/// The numbers of `count` values in a query, such as `$3, $4`.
fn placeholders(first: usize, count: usize) -> String {
    let numbers: Vec<_> = (first..first + count)
        .map(|number| format!("${number}"))
        .collect();
    numbers.join(", ")
}

/// The rows of a `VALUES` list, such as `($3, $4), ($5, $6)`.
fn value_rows(first: usize, rows: usize, columns: usize) -> String {
    let rows: Vec<_> = (0..rows)
        .map(|row| format!("({})", placeholders(first + row * columns, columns)))
        .collect();
    rows.join(", ")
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
