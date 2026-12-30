//! What differs between the database engines, besides the texts of [`super::Sql`].

use std::{io::ErrorKind, path::Path, sync::Arc, time::Duration};

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use sqlx::{
    AnyConnection, AnyPool, Connection, Executor,
    any::{AnyConnectOptions, AnyPoolOptions},
    error::DatabaseError,
    migrate::{Migrate, Migrator},
};
use tokio::time::{Instant, sleep, timeout};
use tracing::warn;

use super::{StoreError, row};
use crate::config::DatabaseConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a starting node waits for another one that prepares the database. The time that its own
/// migrations take does not count.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long it waits before it says so.
const SILENT_WAIT: Duration = Duration::from_secs(3);

const READERS: u32 = 8;

/// A connection to PostgreSQL that was not used for longer than this is tested first, because the
/// server or the network may have closed it. Under load, each query would wait for that test.
const UNTESTED_IDLE_TIME: Duration = Duration::from_secs(1);

/// For all connections. A large sort, or a transaction that changes many pages, would otherwise create a
/// temporary file, which is slow, and impossible in a container that is read-only.
const SQLITE_MEMORY: &str = "PRAGMA temp_store = MEMORY";

const SQLITE_WRITER: &str = "PRAGMA busy_timeout = 0; PRAGMA synchronous = FULL; \
                             PRAGMA wal_autocheckpoint = 1000; PRAGMA cache_size = -16384";

/// For connections that write. PostgreSQL would otherwise wait for a lock without end, and keep the
/// transaction of a node that disappeared.
const POSTGRES_WRITER: &str =
    "SET lock_timeout = '5s'; SET idle_in_transaction_session_timeout = '5s'";

/// The node gives up after the same time, but PostgreSQL would go on with the query.
const POSTGRES_READER: &str = "SET statement_timeout = '10s'";

/// Before the node gives up. So it can tell a statement that is too slow from a server that is away.
const POSTGRES_LOADER: &str = "SET statement_timeout = '8s'";

/// For the statements that work on batches. With a small table, PostgreSQL would plan to read all of
/// it, and keep that plan when the table has grown.
const POSTGRES_BATCHES: &str =
    "SET enable_hashjoin = off; SET enable_mergejoin = off; SET enable_seqscan = off";

/// Ends the migrations of two nodes at the same time. The number is arbitrary, but the one of
/// another app in the same database must be different.
const POSTGRES_MIGRATION: &str =
    "BEGIN ISOLATION LEVEL READ COMMITTED; SELECT pg_advisory_xact_lock(5820937146)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Sqlite,
    Postgres,
}

impl Engine {
    /// The engine with the options for connections to this database.
    pub fn of(database: &DatabaseConfig) -> Result<(Self, AnyConnectOptions), StoreError> {
        let (engine, url) = match database {
            DatabaseConfig::Sqlite(path) => (Self::Sqlite, sqlite_url(path)),
            DatabaseConfig::Postgres(url) => (Self::Postgres, url.expose().to_owned()),
        };
        Ok((engine, url.parse()?))
    }

    /// The start of a transaction that only reads, and sees one moment.
    pub fn begin_read(self) -> &'static str {
        match self {
            Self::Sqlite => "BEGIN",
            Self::Postgres => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        }
    }

    /// The start of a transaction that writes. In SQLite, no other one runs until it ends, and one
    /// that started as a read could not wait for that later. In PostgreSQL, nodes write at the same
    /// time.
    pub fn begin_write(self) -> &'static str {
        match self {
            Self::Sqlite => "BEGIN IMMEDIATE",
            Self::Postgres => "BEGIN ISOLATION LEVEL READ COMMITTED",
        }
    }

    /// During a rolling update an older node can restart after a newer one has migrated, so
    /// migrations this version does not know are accepted.
    pub(super) fn migrator(self) -> Migrator {
        let mut migrator = match self {
            Self::Sqlite => sqlx::migrate!("migrations/sqlite"),
            Self::Postgres => sqlx::migrate!("migrations/postgres"),
        };
        migrator.set_ignore_missing(true);
        migrator
    }

    /// Applies all pending migrations, while other nodes may be doing the same.
    pub async fn prepare(self, options: &AnyConnectOptions) -> Result<(), StoreError> {
        let migrator = self.migrator();
        let mut start = Instant::now();
        let mut is_wait_logged = false;
        loop {
            match self.migrate(&migrator, options).await {
                Ok(true) => return Ok(()),
                Ok(false) => start = Instant::now(),
                Err(StoreError::Database(error))
                    if self.is_locked(&error) && start.elapsed() < PREPARE_TIMEOUT =>
                {
                    if !is_wait_logged && start.elapsed() > SILENT_WAIT {
                        warn!(
                            "waiting to open the database, because another process is writing to it"
                        );
                        is_wait_logged = true;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Applies the first pending migration, and returns whether it was the last one. Each has a
    /// transaction of its own, so that a reader never waits for several tables at once.
    async fn migrate(
        self,
        migrator: &Migrator,
        options: &AnyConnectOptions,
    ) -> Result<bool, StoreError> {
        let connected = timeout(CONNECT_TIMEOUT, AnyConnection::connect_with(options));
        let mut connection = connected.await.map_err(|_| timed_out())??;
        let (settings, begin) = match self {
            // The file keeps this mode. SQLite never waits for another process that turns it on.
            Self::Sqlite => ("PRAGMA journal_mode = WAL", self.begin_write()),
            Self::Postgres => (POSTGRES_WRITER, POSTGRES_MIGRATION),
        };
        connection.execute(settings).await?;
        let mut transaction = connection.begin_with(begin).await?;
        // Under the lock, because another node may have applied some since the last time.
        let table = &migrator.table_name;
        transaction.ensure_migrations_table(table).await?;
        let applied = transaction.list_applied_migrations(table).await?;
        let mut pending = migrator
            .iter()
            .map(|migration| migration.version)
            .filter(|version| applied.iter().all(|applied| applied.version != *version));
        let next = pending.next().unwrap_or(i64::MAX);
        migrator.run_to(next, &mut *transaction).await?;
        transaction.commit().await?;
        connection.close().await?;
        Ok(pending.next().is_none())
    }

    /// Connections for the reads of the API and of background work.
    pub async fn readers(self, options: AnyConnectOptions) -> sqlx::Result<AnyPool> {
        self.pool(READERS, options, &[SQLITE_MEMORY], &[POSTGRES_READER])
            .await
    }

    /// A connection that reads the devices of recipients.
    pub async fn loader(self, options: AnyConnectOptions) -> sqlx::Result<AnyPool> {
        let settings = [POSTGRES_LOADER, POSTGRES_BATCHES];
        self.pool(1, options, &[SQLITE_MEMORY], &settings).await
    }

    /// Connections that write.
    pub async fn writers(
        self,
        connections: u32,
        options: AnyConnectOptions,
    ) -> sqlx::Result<AnyPool> {
        let settings = [POSTGRES_WRITER, POSTGRES_BATCHES];
        let sqlite = [SQLITE_WRITER, SQLITE_MEMORY];
        self.pool(connections, options, &sqlite, &settings).await
    }

    async fn pool(
        self,
        connections: u32,
        options: AnyConnectOptions,
        sqlite: &[&'static str],
        postgres: &[&'static str],
    ) -> sqlx::Result<AnyPool> {
        let settings = match self {
            Self::Sqlite => sqlite,
            Self::Postgres => postgres,
        };
        let settings = settings.to_vec();
        let pool = AnyPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(CONNECT_TIMEOUT)
            .test_before_acquire(false)
            .after_connect(move |connection, _| {
                let settings = settings.clone();
                Box::pin(async move {
                    for setting in settings {
                        connection.execute(setting).await?;
                    }
                    Ok(())
                })
            });
        let pool = match self {
            // There is no network on which a connection could be lost.
            Self::Sqlite => pool,
            Self::Postgres => pool.before_acquire(|connection, usage| {
                Box::pin(async move {
                    if usage.idle_for > UNTESTED_IDLE_TIME {
                        connection.ping().await?;
                    }
                    Ok(true)
                })
            }),
        };
        pool.connect_with(options).await
    }

    /// Whether another node had the lock for writing too long.
    pub fn is_locked(self, error: &sqlx::Error) -> bool {
        const SQLITE_BUSY: i32 = 5;
        const POSTGRES_LOCK_NOT_AVAILABLE: &str = "55P03";
        let code = error.as_database_error().and_then(DatabaseError::code);
        code.is_some_and(|code| match self {
            // Newer codes add more detail above the lowest byte.
            Self::Sqlite => code
                .parse::<i32>()
                .is_ok_and(|code| code & 0xff == SQLITE_BUSY),
            Self::Postgres => code == POSTGRES_LOCK_NOT_AVAILABLE,
        })
    }

    /// Whether a statement of a loader took too long, although the database is there. SQLite always is,
    /// so the node gives up only for this reason.
    pub fn is_too_slow(self, error: &sqlx::Error) -> bool {
        const POSTGRES_QUERY_CANCELED: &str = "57014";
        match self {
            Self::Sqlite => {
                matches!(error, sqlx::Error::Io(error) if error.kind() == ErrorKind::TimedOut)
            }
            Self::Postgres => {
                let code = error.as_database_error().and_then(DatabaseError::code);
                code.as_deref() == Some(POSTGRES_QUERY_CANCELED)
            }
        }
    }

    pub fn failure(self, error: sqlx::Error) -> StoreError {
        if self.refuses(&error) {
            StoreError::Refused(Arc::new(error))
        } else {
            error.into()
        }
    }

    /// Whether the same call can never succeed, because of its data. Other failures end some time, such
    /// as a full disk or a server that restarts.
    fn refuses(self, error: &sqlx::Error) -> bool {
        /// A wrong statement or value, one that is too long, and a constraint.
        const SQLITE_REFUSALS: [i32; 5] = [1, 18, 19, 20, 25];
        /// The classes for wrong values, constraints and wrong statements.
        const POSTGRES_REFUSALS: [&str; 3] = ["22", "23", "42"];
        if row::is_about_content(error) {
            return true;
        }
        let Some(error) = error.as_database_error() else {
            return false;
        };
        let code = error.code().unwrap_or_default();
        match self {
            Self::Sqlite => code
                .parse::<i32>()
                .is_ok_and(|code| SQLITE_REFUSALS.contains(&(code & 0xff))),
            Self::Postgres => POSTGRES_REFUSALS
                .iter()
                .any(|class| code.starts_with(class)),
        }
    }

    /// Whether no write can succeed at the moment, because the database is full, only reads or stops. An
    /// error of the disk, damage or too little memory is none of these: it can come from the rows of one
    /// write, which must not hold the others back.
    pub fn is_broken(self, error: &sqlx::Error) -> bool {
        /// The class of a server that stops or starts.
        const POSTGRES_SHUTDOWN: &str = "57P";
        let code = error.as_database_error().and_then(DatabaseError::code);
        let is_shutdown =
            |code: &str| self == Self::Postgres && code.starts_with(POSTGRES_SHUTDOWN);
        self.is_full(error) || code.as_deref().is_some_and(is_shutdown)
    }

    /// Whether the database is full or only reads. That can last, although it answers.
    pub fn is_full(self, error: &sqlx::Error) -> bool {
        const SQLITE_READONLY: i32 = 8;
        const SQLITE_FULL: i32 = 13;
        const POSTGRES_DISK_FULL: &str = "53100";
        const POSTGRES_READ_ONLY: &str = "25006";
        let code = error.as_database_error().and_then(DatabaseError::code);
        code.is_some_and(|code| match self {
            Self::Sqlite => code
                .parse::<i32>()
                .is_ok_and(|code| matches!(code & 0xff, SQLITE_READONLY | SQLITE_FULL)),
            Self::Postgres => matches!(&*code, POSTGRES_DISK_FULL | POSTGRES_READ_ONLY),
        })
    }

    /// Whether PostgreSQL ended the transaction because it and another one waited for each other. The
    /// same work can succeed at once. SQLite runs only one transaction at a time.
    pub fn is_conflict(self, error: &sqlx::Error) -> bool {
        const SERIALIZATION_FAILURE: &str = "40001";
        const DEADLOCK_DETECTED: &str = "40P01";
        let code = error.as_database_error().and_then(DatabaseError::code);
        self == Self::Postgres
            && matches!(
                code.as_deref(),
                Some(SERIALIZATION_FAILURE | DEADLOCK_DETECTED)
            )
    }
}

/// Encodes the path, because SQLite would read a `?` as the start of options.
fn sqlite_url(path: &Path) -> String {
    let path = path.to_string_lossy();
    format!(
        "sqlite://{}?mode=rwc",
        utf8_percent_encode(&path, NON_ALPHANUMERIC)
    )
}

pub fn timed_out() -> sqlx::Error {
    sqlx::Error::Io(ErrorKind::TimedOut.into())
}
