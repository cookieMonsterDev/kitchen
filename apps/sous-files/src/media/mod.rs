//! Examines and converts files with ffmpeg.

mod color_profile;
mod format;
mod header;
mod image;
mod probe;
mod process;

use std::{fs::File, io, os::unix::fs::OpenOptionsExt, path::Path, time::Duration};

use rustix::fs::OFlags;

pub use format::{ImageFormat, InputFormat};
pub use probe::Picture;

use crate::{model::Media, recipes::JobSpec};

/// What one class of jobs may use.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// For each start of ffmpeg.
    pub timeout: Duration,
    pub memory_bytes: u64,
    pub max_pixels: u64,
}

/// The file of a job in its directory.
pub const INPUT: &str = "input";
/// The empty directory for the products, next to it.
pub const OUTPUT: &str = "output";

/// A file to examine and convert.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    /// Holds [`INPUT`] and [`OUTPUT`]. ffmpeg runs in it.
    pub directory: &'a Path,
    pub format: InputFormat,
    pub limits: Limits,
}

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    /// The file is damaged, or not what its content type says.
    #[error("{0}")]
    InvalidFile(String),
    #[error("{0}")]
    LimitExceeded(String),
    /// ffmpeg gave up on the file.
    #[error("{0}")]
    Failed(String),
    /// ffmpeg ran out of time, memory or threads, or was killed, which can depend on the node.
    #[error("{0}")]
    Stopped(String),
    /// Not the fault of the file.
    #[error("cannot run ffmpeg: {0}")]
    Environment(#[from] io::Error),
}

/// A file that a job made, in the order in which to store it.
#[derive(Clone, Debug, PartialEq)]
pub struct Product {
    /// Relative to [`OUTPUT`], and the end of the bucket key.
    pub name: String,
    pub content_type: &'static str,
    pub media: Media,
}

/// Opens a file that ffmpeg left. A malicious input may have taken over ffmpeg, which could
/// then leave a link to a secret, or a pipe that never opens.
pub fn open_made_file(path: &Path) -> Result<File, MediaError> {
    File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|error| MediaError::Failed(format!("cannot open an output: {error}")))
}

/// Fails when ffmpeg or ffprobe cannot run.
pub async fn check_tools() -> anyhow::Result<()> {
    process::check().await
}

/// Finds out what a file holds, and refuses one that is beyond the limits.
pub async fn examine(source: Source<'_>) -> Result<Picture, MediaError> {
    probe::examine(source).await
}

/// Runs a job on a file that [`examine`] accepted as `picture`.
pub async fn produce(
    spec: &JobSpec,
    source: Source<'_>,
    picture: &Picture,
) -> Result<Vec<Product>, MediaError> {
    match spec {
        JobSpec::Thumbnail { format, sizes } => {
            image::thumbnails(source, picture, *format, sizes).await
        }
        JobSpec::Convert { format } => image::convert(source, picture, *format).await,
    }
}
