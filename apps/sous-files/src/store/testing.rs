use std::path::PathBuf;

use tempfile::TempDir;

use super::Store;
use crate::{
    media::{ImageFormat, OutputFormat},
    model::{JobClass, NewJob, new_id},
    recipes::JobSpec,
};

/// An empty database of its own for one test.
pub struct TestDatabase {
    pub path: PathBuf,
    _directory: TempDir,
}

impl TestDatabase {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self {
            path: directory.path().join("test.db"),
            _directory: directory,
        }
    }

    /// Every call gives another node.
    pub async fn open(&self) -> Store {
        Store::open(&self.path).await.unwrap()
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
