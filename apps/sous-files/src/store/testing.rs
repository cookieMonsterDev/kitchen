use sqlx::{AnyConnection, Connection, Postgres, migrate::MigrateDatabase};
use tempfile::TempDir;
use tokio::sync::OnceCell;
use url::Url;
use uuid::Uuid;

use super::{Engine, Store};
use crate::{
    config::{DatabaseConfig, Secret},
    media::{ImageFormat, OutputFormat},
    model::{JobClass, NewJob, new_id},
    recipes::JobSpec,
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

    /// Every call gives another node.
    pub async fn open(&self) -> Store {
        self.is_created.get_or_init(|| self.create()).await;
        Store::open(&self.config).await.unwrap()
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

/// A conversion of an image.
pub fn new_job(name: &str) -> NewJob {
    NewJob {
        id: new_id("job"),
        name: name.to_owned(),
        class: JobClass::Image,
        spec: JobSpec::Convert {
            format: OutputFormat::Image(ImageFormat::Webp),
        },
    }
}
