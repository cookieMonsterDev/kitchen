//! Runs one suite against both databases.

use std::sync::atomic::{AtomicU32, Ordering};

use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection};
use tempfile::TempDir;

use super::Store;
use crate::config::{DatabaseConfig, DatabaseUrl};

/// The server of `compose.test.yaml`.
const POSTGRES_SERVER: &str = "postgres://postgres:postgres@127.0.0.1:55432";

/// Declares each test twice: `sqlite::<name>`, and `postgres::<name>`, which is ignored
/// unless the services of `compose.test.yaml` run.
macro_rules! store_tests {
    ($($name:ident),+ $(,)?) => {
        mod sqlite {
            $(#[tokio::test]
            async fn $name() {
                super::$name($crate::store::testing::TestDatabase::sqlite()).await;
            })+
        }
        mod postgres {
            $(#[tokio::test]
            #[ignore = "needs compose.test.yaml"]
            async fn $name() {
                super::$name($crate::store::testing::TestDatabase::postgres().await).await;
            })+
        }
    };
}
pub(crate) use store_tests;

/// An empty database of its own for one test.
pub struct TestDatabase {
    pub config: DatabaseConfig,
    _directory: Option<TempDir>,
}

impl TestDatabase {
    pub fn sqlite() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}/test.db", directory.path().display());
        Self {
            config: DatabaseConfig {
                url: DatabaseUrl::Sqlite(url),
                max_connections: 4,
            },
            _directory: Some(directory),
        }
    }

    pub async fn postgres() -> Self {
        static CREATED: AtomicU32 = AtomicU32::new(0);
        let number = CREATED.fetch_add(1, Ordering::Relaxed);
        let name = format!("store_{}_{number}", std::process::id());
        let mut connection = PgConnection::connect(&format!("{POSTGRES_SERVER}/postgres"))
            .await
            .expect("PostgreSQL of compose.test.yaml runs");
        connection
            .execute(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .await
            .unwrap();
        Self {
            config: DatabaseConfig {
                url: DatabaseUrl::Postgres(format!("{POSTGRES_SERVER}/{name}")),
                max_connections: 4,
            },
            _directory: None,
        }
    }

    pub async fn open(&self) -> Store {
        Store::open(&self.config).await.unwrap()
    }
}
