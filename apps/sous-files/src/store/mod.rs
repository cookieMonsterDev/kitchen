//! Durable state in SQLite (one node) or PostgreSQL (many nodes).
//!
//! Both databases run the same SQL. `docs/decisions.md` explains how.

#[cfg(test)]
mod testing;

use std::time::Duration;

use sqlx::{
    AnyPool, Executor, Sqlite,
    any::{AnyPoolOptions, install_default_drivers},
    migrate::{MigrateDatabase, Migrator},
};

use crate::config::{DatabaseConfig, DatabaseUrl};

const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("cannot migrate the schema: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
}

#[derive(Clone)]
pub struct Store {
    reader: AnyPool,
    /// SQLite allows one writer at a time, so its writes share a single connection.
    /// For PostgreSQL this is the same pool as `reader`.
    writer: AnyPool,
}

impl Store {
    /// Connects and applies pending migrations.
    pub async fn open(config: &DatabaseConfig) -> Result<Self, StoreError> {
        install_default_drivers();
        let (reader, writer) = match &config.url {
            DatabaseUrl::Sqlite(url) => {
                Sqlite::create_database(url).await?;
                let writer = sqlite_pool(1).connect(url).await?;
                let reader = sqlite_pool(config.max_connections).connect(url).await?;
                (reader, writer)
            }
            DatabaseUrl::Postgres(url) => {
                let pool = AnyPoolOptions::new()
                    .max_connections(config.max_connections)
                    .acquire_timeout(ACQUIRE_TIMEOUT)
                    .connect(url)
                    .await?;
                (pool.clone(), pool)
            }
        };
        migrator().run(&writer).await?;
        Ok(Self { reader, writer })
    }

    pub async fn ping(&self) -> Result<(), StoreError> {
        self.reader.execute("SELECT 1").await?;
        Ok(())
    }

    pub async fn close(&self) {
        self.reader.close().await;
        self.writer.close().await;
    }
}

/// During a rolling update an older node can restart after a newer one has migrated, so
/// migrations this version does not know are accepted.
fn migrator() -> Migrator {
    let mut migrator = sqlx::migrate!();
    migrator.set_ignore_missing(true);
    migrator
}

fn sqlite_pool(max_connections: u32) -> AnyPoolOptions {
    AnyPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .after_connect(|connection, _| {
            Box::pin(async move {
                connection
                    .execute(
                        "PRAGMA journal_mode = WAL; \
                         PRAGMA synchronous = FULL; \
                         PRAGMA foreign_keys = ON; \
                         PRAGMA busy_timeout = 5000;",
                    )
                    .await?;
                Ok(())
            })
        })
}

#[cfg(test)]
mod tests {
    use sqlx::Executor;

    use super::testing::{TestDatabase, store_tests};

    store_tests!(
        answers_a_ping,
        reopens_a_migrated_database,
        opens_after_a_newer_version_migrated,
        rolls_back_an_unfinished_transaction,
    );

    async fn answers_a_ping(database: TestDatabase) {
        database.open().await.ping().await.unwrap();
    }

    async fn reopens_a_migrated_database(database: TestDatabase) {
        database.open().await.close().await;
        database.open().await.ping().await.unwrap();
    }

    async fn opens_after_a_newer_version_migrated(database: TestDatabase) {
        let store = database.open().await;
        store
            .writer
            .execute(
                "INSERT INTO _sqlx_migrations \
                 (version, description, success, checksum, execution_time) \
                 VALUES (9999, 'from a newer version', TRUE, 'x', 0)",
            )
            .await
            .unwrap();
        store.close().await;

        database.open().await.ping().await.unwrap();
    }

    async fn rolls_back_an_unfinished_transaction(database: TestDatabase) {
        let store = database.open().await;
        let mut transaction = store.writer.begin().await.unwrap();
        transaction
            .execute("CREATE TABLE unfinished (id BIGINT)")
            .await
            .unwrap();
        drop(transaction);

        let result = store.reader.execute("SELECT id FROM unfinished").await;
        assert!(result.is_err());
    }
}
