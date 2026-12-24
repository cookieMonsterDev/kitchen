//! What differs between the database engines. The queries work in all of them.

use std::{path::Path, time::Duration};

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use sqlx::{
    AnyConnection, AnyPool, Connection, Executor,
    any::{AnyConnectOptions, AnyPoolOptions},
    error::DatabaseError,
    migrate::Migrator,
};
use tokio::time::{Instant, sleep, timeout};

use super::StoreError;
use crate::config::DatabaseConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a starting node waits for another one that prepares the database.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);

/// With the writer, these are the 17 connections that the hosting guide names.
const READERS: u32 = 16;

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
    /// PostgreSQL would allow more at a time. Its lock, whose number is arbitrary, ends that. If
    /// the node that has it disappears, PostgreSQL ends its transaction soon.
    pub fn begin_write(self) -> &'static str {
        match self {
            Self::Sqlite => "BEGIN IMMEDIATE",
            Self::Postgres => {
                "BEGIN ISOLATION LEVEL READ COMMITTED; \
                 SET LOCAL lock_timeout = '5s'; \
                 SET LOCAL idle_in_transaction_session_timeout = '5s'; \
                 SELECT pg_advisory_xact_lock(7291846350)"
            }
        }
    }

    /// During a rolling update an older node can restart after a newer one has migrated, so
    /// migrations this version does not know are accepted.
    fn migrator(self) -> Migrator {
        let mut migrator = match self {
            Self::Sqlite => sqlx::migrate!("migrations/sqlite"),
            Self::Postgres => sqlx::migrate!("migrations/postgres"),
        };
        migrator.set_ignore_missing(true);
        migrator
    }

    /// Applies all pending migrations, while other nodes may be doing the same.
    pub async fn prepare(self, options: &AnyConnectOptions) -> Result<(), StoreError> {
        let deadline = Instant::now() + PREPARE_TIMEOUT;
        loop {
            match self.migrate(options).await {
                Err(StoreError::Database(error))
                    if self.is_locked(&error) && Instant::now() < deadline =>
                {
                    sleep(Duration::from_millis(20)).await;
                }
                result => return result,
            }
        }
    }

    async fn migrate(self, options: &AnyConnectOptions) -> Result<(), StoreError> {
        let connected = timeout(CONNECT_TIMEOUT, AnyConnection::connect_with(options));
        let mut connection = connected.await.map_err(|_| timed_out())??;
        if self == Self::Sqlite {
            // The file keeps this mode. SQLite never waits for another node that turns it on.
            connection.execute("PRAGMA journal_mode = WAL").await?;
        }
        let mut transaction = connection.begin_with(self.begin_write()).await?;
        self.migrator().run(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(connection.close().await?)
    }

    /// Connections for reads, which run next to each other and to a write. In the rare moments when
    /// SQLite locks the whole file, such as after a crash, they wait 5 seconds, the default of sqlx.
    pub async fn readers(self, options: AnyConnectOptions) -> sqlx::Result<AnyPool> {
        self.pool(READERS).connect_with(options).await
    }

    /// The connection for writes. They run one at a time, so more would only wait.
    pub async fn writer(self, options: AnyConnectOptions) -> sqlx::Result<AnyPool> {
        let pool = match self {
            // The writer waits for its turn itself.
            Self::Sqlite => self.pool(1).after_connect(|connection, _| {
                Box::pin(async {
                    let settings = "PRAGMA busy_timeout = 0; PRAGMA synchronous = FULL";
                    connection.execute(settings).await?;
                    Ok(())
                })
            }),
            Self::Postgres => self.pool(1),
        };
        pool.connect_with(options).await
    }

    fn pool(self, connections: u32) -> AnyPoolOptions {
        AnyPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(CONNECT_TIMEOUT)
            // There is no network on which a connection to SQLite could be lost.
            .test_before_acquire(self == Self::Postgres)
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
