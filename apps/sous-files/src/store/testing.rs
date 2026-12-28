use std::{sync::Mutex, time::Duration};

use futures_util::future::try_join_all;
use kitchen_config::Secret;
use sqlx::{
    Any, AnyConnection, AssertSqlSafe, Connection, Executor, Postgres, Row,
    any::install_default_drivers, migrate::MigrateDatabase, pool::PoolConnection,
};
use tempfile::TempDir;
use tokio::sync::OnceCell;
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
    instrument::{WithDispatch, WithSubscriber},
};
use tracing_subscriber::{
    layer::{Context, Layer, SubscriberExt},
    registry,
};
use url::Url;
use uuid::Uuid;

use super::{DeletedUpload, Engine, Leased, Store, StoreError};
use crate::{
    config::DatabaseConfig,
    media::{ImageFormat, OutputFormat},
    model::{JobClass, NewJob, Upload, new_id},
    recipes::JobSpec,
    testing::LEASE,
    webhooks::upload_event,
};

pub use super::pruning::PAGE;

/// The URL of a PostgreSQL server that the tests use instead of SQLite.
const SERVER_VARIABLE: &str = "TEST_DATABASE_URL";

/// An empty database of its own for one test.
pub struct TestDatabase {
    config: DatabaseConfig,
    is_created: OnceCell<()>,
    loses_answers: bool,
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
            loses_answers: false,
            _directory: directory,
        }
    }

    /// Stores what its nodes write, but none of them gets an answer to a commit.
    pub fn that_loses_answers() -> Self {
        Self {
            loses_answers: true,
            ..Self::new()
        }
    }

    /// Every call gives another node.
    pub async fn open(&self) -> Store {
        self.try_open().await.unwrap()
    }

    pub async fn try_open(&self) -> Result<Store, StoreError> {
        self.is_created.get_or_init(|| self.create()).await;
        let mut store = Store::open(&self.config).await?;
        if self.loses_answers {
            store.writer.lose_answers();
        }
        Ok(store)
    }

    /// Prepares the database like a version whose last migration is this one.
    pub async fn migrate_to(&self, version: i64) {
        // Otherwise done by the first store.
        install_default_drivers();
        self.is_created.get_or_init(|| self.create()).await;
        let (engine, _) = Engine::of(&self.config).unwrap();
        let (migrator, mut connection) = (engine.migrator(), self.connect().await);
        migrator.run_to(version, &mut connection).await.unwrap();
    }

    /// A connection next to those of the nodes.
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

/// The steps in which the database runs a query, which needs no values for that.
pub async fn query_plan(store: &Store, query: &str) -> String {
    let mut connection = store.reader.acquire().await.unwrap();
    let explain = match store.engine {
        Engine::Sqlite => "EXPLAIN QUERY PLAN",
        Engine::Postgres => {
            // An empty table needs no index.
            let changed = connection.execute("SET enable_seqscan = off");
            changed.await.unwrap();
            "EXPLAIN (GENERIC_PLAN)"
        }
    };
    let query = AssertSqlSafe(format!("{explain} {query}"));
    let steps = connection.fetch_all(query).await.unwrap();
    let steps = steps.iter().map(|step| step.get(step.len() - 1));
    steps.collect::<Vec<&str>>().join("\n")
}

/// Calls `action` between two queries of `work`: after the first one that contains `query`, and
/// before `work` goes on. Only PostgreSQL logs its queries on the thread that waits for them, which
/// this relies on.
pub fn act_after<W>(
    query: &'static str,
    action: impl FnOnce() + Send + 'static,
    work: W,
) -> WithDispatch<W> {
    let action = Mutex::new(Some(action));
    work.with_subscriber(registry().with(AfterQuery { query, action }))
}

struct AfterQuery<A> {
    query: &'static str,
    action: Mutex<Option<A>>,
}

impl<S: Subscriber, A: FnOnce() + Send + 'static> Layer<S> for AfterQuery<A> {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut query = Query(String::new());
        event.record(&mut query);
        if query.0.contains(self.query) {
            let action = self.action.lock().unwrap().take();
            if let Some(action) = action {
                action();
            }
        }
    }
}

/// The text of a query in the log.
struct Query(String);

impl Visit for Query {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "db.statement" {
            value.clone_into(&mut self.0);
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

/// What asked for a check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckReason {
    Signal,
    Schedule,
}

impl Store {
    /// Takes every connection for reads, so that no read gets an answer until they are dropped.
    pub async fn take_readers(&self) -> Vec<PoolConnection<Any>> {
        let count = self.reader.options().get_max_connections();
        let connections = (0..count).map(|_| self.reader.acquire());
        try_join_all(connections).await.unwrap()
    }

    /// Makes every later write fail before it reaches the database.
    pub async fn close_writer(&self) {
        self.writer.close().await;
    }

    /// Waits for its turn behind the reads that wait already.
    pub async fn take_reader(&self) -> PoolConnection<Any> {
        self.reader.acquire().await.unwrap()
    }

    /// As an older node does it, also for a deleted upload.
    pub async fn restart_jobs(&self) {
        let restart = "UPDATE jobs SET status = 'pending', due_at = 1, error = NULL";
        sqlx::query(restart).execute(&self.reader).await.unwrap();
    }

    /// Deletes an upload of the API key `web`.
    pub async fn delete(&self, id: &str) -> DeletedUpload {
        let deleted = self.delete_upload("web", id, LEASE, upload_event).await;
        deleted.unwrap().unwrap()
    }

    /// Leases due checks that this asked for. No signalled one may be due when scheduled ones are
    /// wanted, because it would come first.
    pub async fn take_checks_for(
        &self,
        reason: CheckReason,
        bucket: &str,
        limit: u32,
        lease_duration: Duration,
    ) -> Result<Vec<Leased<Upload>>, StoreError> {
        let scheduled_limit = match reason {
            CheckReason::Signal => 0,
            CheckReason::Schedule => limit,
        };
        let taken = self
            .take_checks(bucket, limit, scheduled_limit, lease_duration)
            .await?;
        if reason == CheckReason::Signal {
            return Ok(taken.signalled);
        }
        assert!(taken.signalled.is_empty(), "a signalled check is due");
        Ok(taken.scheduled)
    }
}

/// A conversion of an image.
pub fn new_job(name: &str) -> NewJob {
    NewJob {
        id: new_id("job"),
        name: name.to_owned(),
        class: JobClass::Image,
        spec: JobSpec::Convert {
            format: OutputFormat::Image(ImageFormat::Webp),
            quality: None,
        },
    }
}
