//! What differs between the database engines. The queries work in all of them.

use std::{path::Path, time::Duration};

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use sqlx::{
    AnyConnection, AnyPool, Connection, Executor,
    any::{AnyConnectOptions, AnyPoolOptions},
    error::DatabaseError,
    migrate::{Migrate, Migrator},
};
use tokio::time::{Instant, sleep, timeout};
use tracing::warn;

use super::StoreError;
use crate::config::DatabaseConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a starting node waits for another one that prepares the database. The time that its own
/// migrations take does not count.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long it waits before it says so. Nodes that start together often wait for a moment. An attempt
/// can wait for the lock for 5 seconds itself, so it mostly says it after the first of them.
const SILENT_WAIT: Duration = Duration::from_secs(3);

/// With the writer, these are the 17 connections that the hosting guide names.
const READERS: u32 = 16;

/// A connection to PostgreSQL that was not used for longer than this is tested first, because the
/// server or the network may have closed it. Under load, each query would wait for that test.
pub const UNTESTED_IDLE_TIME: Duration = Duration::from_secs(1);

/// For connections that write. PostgreSQL would otherwise wait for a lock without end, and keep the
/// transaction of a node that disappeared.
const POSTGRES_TIME_LIMITS: &str =
    "SET lock_timeout = '5s'; SET idle_in_transaction_session_timeout = '5s'";

/// For connections that read. The node gives up after the same time, but PostgreSQL would go on with
/// the query.
const POSTGRES_READ_LIMIT: &str = "SET statement_timeout = '10s'";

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

    /// The start of a transaction that writes. No other one runs until it ends, also on other
    /// nodes. A transaction that started as a read could not wait for that later.
    ///
    /// PostgreSQL would allow more at a time. Its lock, whose number is arbitrary, ends that.
    pub fn begin_write(self) -> &'static str {
        match self {
            Self::Sqlite => "BEGIN IMMEDIATE",
            Self::Postgres => {
                "BEGIN ISOLATION LEVEL READ COMMITTED; SELECT pg_advisory_xact_lock(7291846350)"
            }
        }
    }

    /// Whether nodes that want to write get their turns in order. Those that share a SQLite file
    /// can only try again and again.
    pub fn queues_writers(self) -> bool {
        self == Self::Postgres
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
        self.prepare_with(&self.migrator(), options).await
    }

    pub(super) async fn prepare_with(
        self,
        migrator: &Migrator,
        options: &AnyConnectOptions,
    ) -> Result<(), StoreError> {
        let mut start = Instant::now();
        let mut is_wait_logged = false;
        loop {
            match self.migrate(migrator, options).await {
                Ok(true) => return Ok(()),
                Ok(false) => start = Instant::now(),
                Err(StoreError::Database(error))
                    if self.is_locked(&error) && start.elapsed() < PREPARE_TIMEOUT =>
                {
                    if !is_wait_logged && start.elapsed() > SILENT_WAIT {
                        warn!(
                            "waiting to open the database, because another node is writing to it"
                        );
                        is_wait_logged = true;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Applies the first pending migration, and returns whether it was the last one.
    ///
    /// Each has a transaction of its own. In a common one, PostgreSQL would keep the tables of the
    /// first migrations locked, and a reader that waits for one of them while it holds the table of a
    /// later migration would be a deadlock.
    async fn migrate(
        self,
        migrator: &Migrator,
        options: &AnyConnectOptions,
    ) -> Result<bool, StoreError> {
        let connected = timeout(CONNECT_TIMEOUT, AnyConnection::connect_with(options));
        let mut connection = connected.await.map_err(|_| timed_out())??;
        let settings = match self {
            // The file keeps this mode. SQLite never waits for another node that turns it on.
            Self::Sqlite => "PRAGMA journal_mode = WAL",
            Self::Postgres => POSTGRES_TIME_LIMITS,
        };
        connection.execute(settings).await?;
        let mut transaction = connection.begin_with(self.begin_write()).await?;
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

    /// Connections for reads, which run next to each other and to a write. In the rare moments when
    /// SQLite locks the whole file, such as after a crash, they wait 5 seconds, the default of sqlx.
    pub async fn readers(self, options: AnyConnectOptions) -> sqlx::Result<AnyPool> {
        let pool = self.pool(READERS);
        let pool = match self {
            Self::Sqlite => pool,
            Self::Postgres => pool.after_connect(|connection, _| {
                Box::pin(async move {
                    connection.execute(POSTGRES_READ_LIMIT).await?;
                    Ok(())
                })
            }),
        };
        pool.connect_with(options).await
    }

    /// The connection for writes. They run one at a time, so more would only wait.
    pub async fn writer(self, options: AnyConnectOptions) -> sqlx::Result<AnyPool> {
        let settings = match self {
            // The writer waits for its turn itself. After this many pages, a commit also copies them
            // from the WAL to the database, and the next writes of this node wait for that. The
            // default is 1000.
            Self::Sqlite => {
                "PRAGMA busy_timeout = 0; PRAGMA synchronous = FULL; \
                 PRAGMA wal_autocheckpoint = 250"
            }
            Self::Postgres => POSTGRES_TIME_LIMITS,
        };
        let pool = self.pool(1).after_connect(move |connection, _| {
            Box::pin(async move {
                connection.execute(settings).await?;
                Ok(())
            })
        });
        pool.connect_with(options).await
    }

    fn pool(self, connections: u32) -> AnyPoolOptions {
        let pool = AnyPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(CONNECT_TIMEOUT)
            .test_before_acquire(false);
        match self {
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
        }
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
    sqlx::Error::Io(std::io::ErrorKind::TimedOut.into())
}
