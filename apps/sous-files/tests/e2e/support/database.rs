use std::process::{Command, Stdio};

use tempfile::TempDir;
use uuid::Uuid;

use super::server::is_image_tested;

/// An empty database of its own for one test. It outlives the servers that use it.
pub enum Database {
    Directory(TempDir),
    /// The name of a Docker volume. A bind mount would not do: on Linux the user of the
    /// image cannot write to it.
    Volume(String),
}

impl Database {
    pub fn new() -> Self {
        if is_image_tested() {
            Self::Volume(format!("e2e_{}", Uuid::now_v7().simple()))
        } else {
            Self::Directory(tempfile::tempdir().unwrap())
        }
    }

    /// The path for the server under test.
    pub fn path(&self) -> String {
        match self {
            Self::Directory(directory) => {
                format!("{}/sous-files.db", directory.path().display())
            }
            Self::Volume(_) => "/data/sous-files.db".to_owned(),
        }
    }

    /// What to mount at `/data` of the container.
    pub fn volume(&self) -> Option<&str> {
        match self {
            Self::Directory(_) => None,
            Self::Volume(name) => Some(name),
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
