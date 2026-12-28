use std::process::{Command, Stdio};

use reqwest::Url;
use sqlx::{
    AnyConnection, Connection, Executor, Postgres, any::install_default_drivers,
    migrate::MigrateDatabase,
};
use tempfile::TempDir;
use tokio::{runtime::Handle, task::block_in_place};
use uuid::Uuid;

use super::{gate::Gate, server::is_image_tested};

/// The URL of the PostgreSQL server in `compose.test.yaml`, if the servers under test use it.
const SERVER_VARIABLE: &str = "TEST_DATABASE_URL";

/// The host and port of that server for containers of the same network.
const CONTAINER_ADDRESS: (&str, u16) = ("postgres", 5432);

/// An empty database of its own for one test. It outlives the servers that use it.
pub enum Database {
    /// Has a SQLite file.
    Directory(TempDir),
    /// The name of a Docker volume with a SQLite file. A bind mount would not do: on Linux the
    /// user of the image cannot write to it.
    Volume(String),
    /// The URL of a PostgreSQL database for the tests.
    Postgres(Url),
}

impl Database {
    pub fn new() -> Self {
        let name = format!("e2e_{}", Uuid::now_v7().simple());
        if let Ok(server) = std::env::var(SERVER_VARIABLE) {
            let mut url = Url::parse(&server).unwrap();
            url.set_path(&name);
            let created = Postgres::create_database(url.as_str());
            block_in_place(|| Handle::current().block_on(created)).unwrap();
            Self::Postgres(url)
        } else if is_image_tested() {
            Self::Volume(name)
        } else {
            Self::Directory(tempfile::tempdir().unwrap())
        }
    }

    /// One on a disk of this size in memory. Only for a tested image.
    pub fn on_small_disk(megabytes: u32) -> Self {
        let name = format!("e2e_{}", Uuid::now_v7().simple());
        let options = format!("o=size={megabytes}m,uid=10001,mode=0700");
        let status = Command::new("docker")
            .args(["volume", "create", "--opt", "type=tmpfs"])
            .args(["--opt", "device=tmpfs", "--opt", &options, &name])
            .stdout(Stdio::null())
            .status();
        assert!(status.unwrap().success());
        Self::Volume(name)
    }

    /// The variable that names it for the server under test, and its value.
    pub fn variable(&self) -> (&'static str, String) {
        match self {
            Self::Directory(directory) => {
                let path = directory.path().join("sous-files.db");
                ("DATABASE_PATH", path.to_str().unwrap().to_owned())
            }
            Self::Volume(_) => ("DATABASE_PATH", "/data/sous-files.db".to_owned()),
            Self::Postgres(url) if is_image_tested() => {
                let (host, port) = CONTAINER_ADDRESS;
                ("DATABASE_URL", at(url, host, port))
            }
            Self::Postgres(url) => ("DATABASE_URL", url.to_string()),
        }
    }

    /// A gate to the database server, and the URL of this database behind it. `None` for SQLite.
    pub async fn gate(&self) -> Option<(Gate, String)> {
        let Self::Postgres(url) = self else {
            return None;
        };
        let gate = Gate::to(url.as_str()).await;
        let address = Url::parse(&gate.url).unwrap();
        let url = at(url, address.host_str().unwrap(), address.port().unwrap());
        Some((gate, url))
    }

    /// A connection next to those of the servers. Not for a volume, whose files are out of reach.
    pub async fn connect(&self) -> AnyConnection {
        let url = match self {
            Self::Postgres(url) => url.to_string(),
            _ => format!("sqlite://{}", self.variable().1),
        };
        install_default_drivers();
        AnyConnection::connect(&url).await.unwrap()
    }

    /// Keeps the servers from writing until the connection is closed.
    pub async fn lock(&self) -> AnyConnection {
        let statement = match self {
            // The lock that every write of a server takes, also when it starts.
            Self::Postgres(_) => "BEGIN; SELECT pg_advisory_xact_lock(7291846350)",
            _ => "BEGIN IMMEDIATE",
        };
        let mut connection = self.connect().await;
        connection.execute(statement).await.unwrap();
        connection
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
            let _ = Command::new("docker")
                .args(["volume", "rm", "--force", name])
                .stdout(Stdio::null())
                .status();
        }
    }
}

/// The same URL with another address.
fn at(url: &Url, host: &str, port: u16) -> String {
    let mut url = url.clone();
    url.set_host(Some(host)).unwrap();
    url.set_port(Some(port)).unwrap();
    url.to_string()
}
