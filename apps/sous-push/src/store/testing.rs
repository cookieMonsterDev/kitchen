use std::{sync::Arc, time::Duration};

use kitchen_config::Secret;
use reqwest::Url;
use sqlx::{AnyConnection, Connection, Executor, Postgres, migrate::MigrateDatabase};
use tempfile::TempDir;
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{
    Accepted, DueWait, Engine, Held, IdempotencyKey, NewMessage, Queue, Recorded, Results, Store,
    StoreError, StoreOptions, writer::testing::LostAnswer,
};
use crate::{
    config::{Config, DatabaseConfig},
    message::Message,
    model::Lane,
    reason::Reason,
    telemetry::Metrics,
    webhooks::EventBuilder,
};

/// The URL of a PostgreSQL server that the tests use instead of SQLite.
const SERVER_VARIABLE: &str = "TEST_DATABASE_URL";

/// An empty database of its own for one test.
pub struct TestDatabase {
    config: DatabaseConfig,
    is_created: OnceCell<()>,
    _directory: TempDir,
}

impl TestDatabase {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let config = match std::env::var(SERVER_VARIABLE) {
            Ok(server) => {
                let mut url = Url::parse(&server).unwrap();
                url.set_path(&format!("test_{}", Uuid::now_v7().simple()));
                DatabaseConfig::Postgres(Secret::new(url))
            }
            // SQLite and URLs give a meaning to some of these characters.
            Err(_) => DatabaseConfig::Sqlite(directory.path().join("test ?#%20.db")),
        };
        Self {
            config,
            is_created: OnceCell::new(),
            _directory: directory,
        }
    }

    /// Every call gives another node. The events are those of the apps in `Config::for_tests`.
    pub async fn open(&self) -> Store {
        let config = Config::for_tests("/unused".as_ref());
        let options = StoreOptions {
            lease_duration: Duration::from_secs(30),
            events: EventBuilder::new(&config.apps, &config.webhooks),
            metrics: Metrics::default(),
        };
        self.open_with(options).await.unwrap()
    }

    pub async fn open_with(&self, options: StoreOptions) -> Result<Store, StoreError> {
        self.is_created.get_or_init(|| self.create()).await;
        Store::open(&self.config, options).await
    }

    /// A connection next to those of the nodes, after the first one is open.
    pub async fn connect(&self) -> AnyConnection {
        let (_, options) = Engine::of(&self.config).unwrap();
        AnyConnection::connect_with(&options).await.unwrap()
    }

    /// Creates a database in the server. A SQLite file is created when it is opened.
    async fn create(&self) {
        if let DatabaseConfig::Postgres(url) = &self.config {
            Postgres::create_database(url.expose()).await.unwrap();
        }
    }
}

/// The calls that need a lease, with the number that the node has now.
impl Store {
    pub async fn accept_now(
        &self,
        messages: Vec<NewMessage>,
        key: Option<IdempotencyKey>,
    ) -> Result<Accepted, StoreError> {
        self.accept(self.lease.node(), messages, key).await
    }

    pub async fn record_now(&self, results: Results) -> Result<Recorded, StoreError> {
        self.record(self.lease.node(), Arc::new(results)).await
    }

    pub async fn release_now(&self, held: Held, reason: Reason) -> Result<(), StoreError> {
        self.release(self.lease.node(), held, reason).await
    }

    pub async fn take_messages_now(
        &self,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<Message>, StoreError> {
        self.take_messages(self.lease.node(), lane, limit).await
    }

    /// The next messages are not stored, as when the disk is full. Then the writer takes a new connection,
    /// which works.
    pub async fn refuse_next_write(&self) {
        let setting = match self.engine {
            Engine::Sqlite => "PRAGMA query_only = on",
            Engine::Postgres => "SET default_transaction_read_only = on",
        };
        let set = self
            .writer
            .run(Queue::Accept, setting, |setting, connection| {
                Box::pin(async move { connection.execute(*setting).await.map(|_| ()) })
            });
        set.await.unwrap();
    }

    /// The next messages are not stored, because PostgreSQL ends their connection, as when it stops.
    /// Returns whether this is PostgreSQL.
    pub async fn end_next_write(&self, database: &TestDatabase) -> bool {
        if self.engine == Engine::Sqlite {
            return false;
        }
        let process = "SELECT pg_backend_pid()";
        let process = self
            .writer
            .run(Queue::Accept, process, |process, connection| {
                Box::pin(sqlx::query_scalar::<_, i32>(*process).fetch_one(connection))
            });
        let end = sqlx::query("SELECT pg_terminate_backend($1)").bind(process.await.unwrap());
        end.execute(&mut database.connect().await).await.unwrap();
        true
    }

    /// The next commit works, but its answer never comes.
    pub fn lose_answer(&self) {
        self.writer.lose_answer(0, LostAnswer::Stored);
    }

    pub async fn take_waiting_now(
        &self,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<DueWait>, StoreError> {
        self.take_waiting(self.lease.node(), lane, limit).await
    }
}
