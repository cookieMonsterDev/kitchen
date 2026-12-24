//! Durable state in one SQLite file, which the nodes of a machine can share, or in PostgreSQL, for
//! nodes on several machines.

mod engine;
mod events;
mod jobs;
mod lease;
mod row;
#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;
mod uploads;
mod writer;

use std::{sync::Arc, time::Duration};

use sqlx::{AnyConnection, AnyPool, migrate::MigrateError};
use tokio::{sync::Notify, time::timeout};

use crate::config::DatabaseConfig;
use engine::Engine;
use writer::Writer;

pub use jobs::{JobWork, RetryOutcome};
pub use lease::{Lease, Leased, Queue};
pub use uploads::{CheckReason, CreateOutcome, UploadDetails, WaitingLimits};

/// Time for a read, or for a transaction that writes, with the wait for its turn. When the network
/// or the server of a database fails, no answer may ever come.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the database failed: {0}")]
    Database(Arc<sqlx::Error>),
    #[error("too many writes are waiting")]
    Busy,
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
    /// Wakes this node's workers without waiting for their next poll.
    pub checks_wanted: Arc<Notify>,
    pub jobs_wanted: Arc<Notify>,
    pub deliveries_wanted: Arc<Notify>,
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
            checks_wanted: Arc::default(),
            jobs_wanted: Arc::default(),
            deliveries_wanted: Arc::default(),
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
        Ok(run_on(&self.reader, work).await?)
    }

    pub async fn close(&self) {
        self.reader.close().await;
        self.writer.close().await;
    }
}

/// Runs `work` on a connection of `pool`. If it takes too long, the connection is given up.
async fn run_on<T>(
    pool: &AnyPool,
    work: impl AsyncFnOnce(&mut AnyConnection) -> sqlx::Result<T>,
) -> sqlx::Result<T> {
    let mut connection = pool.acquire().await?;
    let result = timeout(ANSWER_TIMEOUT, work(&mut connection)).await;
    result.unwrap_or_else(|_| {
        connection.close_on_drop();
        Err(engine::timed_out())
    })
}
