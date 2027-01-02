use std::process::{Command, Stdio};

use reqwest::Url;
use sqlx::{
    AnyConnection, Connection, Executor, Postgres, any::install_default_drivers,
    migrate::MigrateDatabase, query_scalar,
};
use tempfile::TempDir;
use tokio::{runtime::Handle, task::block_in_place};
use uuid::Uuid;

use super::{Gate, host, is_image_tested};

/// The URL of the PostgreSQL server in `compose.test.yaml`, if the servers under test use it.
const SERVER_VARIABLE: &str = "TEST_DATABASE_URL";

const TABLES: [&str; 13] = [
    "nodes",
    "open_messages",
    "waiting",
    "messages",
    "deliveries",
    "idempotency_keys",
    "event_batches",
    "provider_alerts",
    "erasures",
    "chores",
    "devices",
    "users",
    "user_counters",
];

/// An empty database of its own for one test. It outlives the servers that use it.
pub enum Database {
    /// Has a SQLite file.
    Directory(TempDir),
    /// The name of a Docker volume with a SQLite file. A bind mount would not do: on Linux the user
    /// of the image cannot write to it.
    Volume(String),
    Postgres(Url),
}

impl Database {
    pub fn new() -> Self {
        let name = format!("sous-push-e2e-{}", Uuid::now_v7().simple());
        if let Ok(server) = std::env::var(SERVER_VARIABLE) {
            let mut url = Url::parse(&server).unwrap();
            url.set_path(&name);
            let created = Postgres::create_database(url.as_str());
            block_in_place(|| Handle::current().block_on(created)).unwrap();
            Self::Postgres(url)
        } else if is_image_tested() {
            docker(&["volume", "create", "--label", "sous-push=1", &name]);
            Self::Volume(name)
        } else {
            Self::Directory(tempfile::tempdir().unwrap())
        }
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self, Self::Postgres(_))
    }

    /// The variable that names it for the server under test, and its value.
    pub fn variable(&self) -> (&'static str, String) {
        match self {
            Self::Directory(directory) => {
                let path = directory.path().join("sous-push.db");
                ("DATABASE_PATH", path.to_str().unwrap().to_owned())
            }
            Self::Volume(_) => ("DATABASE_PATH", "/data/sous-push.db".to_owned()),
            Self::Postgres(url) => ("DATABASE_URL", at(url, url.port().unwrap())),
        }
    }

    /// A gate to the PostgreSQL server, and the URL of this database behind it.
    pub async fn gate(&self) -> (Gate, String) {
        let Self::Postgres(url) = self else {
            panic!("a file has no gate");
        };
        let gate = Gate::to(url.port().unwrap()).await;
        let url = at(url, gate.port());
        (gate, url)
    }

    /// A connection next to those of the servers. `None` for a volume, whose files are out of reach.
    pub async fn connect(&self) -> Option<AnyConnection> {
        let url = match self {
            Self::Postgres(url) => url.to_string(),
            Self::Directory(_) => format!("sqlite://{}", self.variable().1),
            Self::Volume(_) => return None,
        };
        install_default_drivers();
        Some(AnyConnection::connect(&url).await.unwrap())
    }

    /// Keeps the servers from writing until the connection is closed. Only for a file.
    pub async fn lock(&self) -> Option<AnyConnection> {
        assert!(!self.is_postgres(), "PostgreSQL has no such lock");
        let mut connection = self.connect().await?;
        connection.execute("BEGIN IMMEDIATE").await.unwrap();
        Some(connection)
    }

    /// The rows of all tables as texts, with binary values in hexadecimal. `None` for a volume.
    pub async fn rows(&self) -> Option<Vec<(&'static str, String)>> {
        let mut connection = self.connect().await?;
        let mut rows = Vec::new();
        for table in TABLES {
            let statement = if self.is_postgres() {
                format!("SELECT t::text FROM {table} t")
            } else {
                let names = format!("SELECT name FROM pragma_table_info('{table}')");
                let names: Vec<String> = query_scalar(sqlx::AssertSqlSafe(names))
                    .fetch_all(&mut connection)
                    .await
                    .unwrap();
                let columns = names.iter().map(|name| format!("quote({name})"));
                let columns: Vec<_> = columns.collect();
                format!("SELECT {} FROM {table}", columns.join(" || ',' || "))
            };
            let texts: Vec<String> = query_scalar(sqlx::AssertSqlSafe(statement))
                .fetch_all(&mut connection)
                .await
                .unwrap();
            rows.extend(texts.into_iter().map(|text| (table, text.to_lowercase())));
        }
        Some(rows)
    }

    /// What to mount at `/data` of the container.
    pub fn volume(&self) -> Option<&str> {
        match self {
            Self::Volume(name) => Some(name),
            Self::Directory(_) | Self::Postgres(_) => None,
        }
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Self::Volume(name) = self {
            docker(&["volume", "rm", "--force", name]);
        }
    }
}

fn docker(arguments: &[&str]) {
    let status = Command::new("docker")
        .args(arguments)
        .stdout(Stdio::null())
        .status();
    assert!(status.unwrap().success(), "docker {arguments:?}");
}

/// The same URL for the server under test, with this port.
fn at(url: &Url, port: u16) -> String {
    let mut url = url.clone();
    url.set_host(Some(host())).unwrap();
    url.set_port(Some(port)).unwrap();
    url.to_string()
}
