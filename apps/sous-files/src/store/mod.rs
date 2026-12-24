//! Durable state in one SQLite file, which the nodes of a machine can share.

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

use std::{path::Path, sync::Arc, time::Duration};

use sqlx::{
    SqlitePool,
    error::DatabaseError,
    migrate::{MigrateError, Migrator},
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tokio::{
    sync::Notify,
    time::{Instant, sleep},
};

use writer::Writer;

pub use jobs::{JobWork, RetryOutcome};
pub use lease::{Lease, Leased, Queue};
pub use uploads::{CheckReason, CreateOutcome, IdempotencyLookup, UploadDetails, WaitingLimits};

/// Connections for reads, which run next to each other and to a write.
const READERS: u32 = 16;

/// How long a read waits for a free connection, and in the rare moments when SQLite locks the
/// whole file, such as after a crash.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a starting node waits for another one that prepares the file.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);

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
    reader: SqlitePool,
    writer: Writer,
    /// Wakes this node's workers without waiting for their next poll.
    pub checks_wanted: Arc<Notify>,
    pub jobs_wanted: Arc<Notify>,
    pub deliveries_wanted: Arc<Notify>,
}

impl Store {
    /// Opens the file, or creates it, and applies pending migrations.
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .busy_timeout(BUSY_TIMEOUT);
        // The writer waits for its turn itself.
        let for_writer = options.clone().busy_timeout(Duration::ZERO);
        Ok(Self {
            writer: Writer::start(prepare(&for_writer).await?),
            reader: connect(READERS, options).await?,
            checks_wanted: Arc::default(),
            jobs_wanted: Arc::default(),
            deliveries_wanted: Arc::default(),
        })
    }

    /// Fails when the database cannot be read.
    pub async fn ping(&self) -> Result<(), StoreError> {
        sqlx::query("SELECT id FROM uploads LIMIT 1")
            .fetch_optional(&self.reader)
            .await?;
        Ok(())
    }

    pub async fn close(&self) {
        self.reader.close().await;
        self.writer.close().await;
    }
}

async fn connect(connections: u32, options: SqliteConnectOptions) -> sqlx::Result<SqlitePool> {
    SqlitePoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(BUSY_TIMEOUT)
        // There is no network on which a connection could be lost.
        .test_before_acquire(false)
        .connect_with(options)
        .await
}

/// Prepares the file while other nodes may be doing the same. The options tell SQLite not to
/// wait for them, and while another node turns on WAL, it never would.
async fn prepare(options: &SqliteConnectOptions) -> Result<SqlitePool, StoreError> {
    let deadline = Instant::now() + PREPARE_TIMEOUT;
    loop {
        match migrate(options.clone()).await {
            Err(StoreError::Database(error)) if is_locked(&error) && Instant::now() < deadline => {
                sleep(Duration::from_millis(20)).await;
            }
            result => return result,
        }
    }
}

fn is_locked(error: &sqlx::Error) -> bool {
    // Newer codes of SQLite add more detail above the lowest byte.
    const SQLITE_BUSY: i32 = 5;
    let code = error.as_database_error().and_then(DatabaseError::code);
    code.and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| code & 0xff == SQLITE_BUSY)
}

/// Applies all pending migrations in one transaction, and returns the pool for writes. SQLite
/// runs one write at a time, so more connections would only wait.
async fn migrate(options: SqliteConnectOptions) -> Result<SqlitePool, StoreError> {
    let pool = connect(1, options).await?;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    migrator().run(&mut *transaction).await?;
    transaction.commit().await?;
    Ok(pool)
}

/// During a rolling update an older node can restart after a newer one has migrated, so
/// migrations this version does not know are accepted.
fn migrator() -> Migrator {
    let mut migrator = sqlx::migrate!();
    migrator.set_ignore_missing(true);
    migrator
}
