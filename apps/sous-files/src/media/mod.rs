//! Examines and converts files with ffmpeg.

mod audio;
mod color_profile;
mod encoding;
mod format;
mod header;
mod hls;
mod image;
mod probe;
mod process;
mod quality;
#[cfg(test)]
mod testing;
mod video;

use std::{fs::File, io, os::unix::fs::OpenOptionsExt, path::Path, time::Duration};

use rustix::fs::OFlags;

pub use format::{
    AudioFormat, Fit, ImageFormat, InputFormat, InputKind, OutputFormat, VideoFormat,
};
pub use probe::Contents;
pub use quality::Quality;

use crate::{model::Media, recipes::JobSpec};

/// What a job may use, and which files it accepts.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// For each start of ffmpeg.
    pub timeout: Duration,
    pub memory_bytes: u64,
    /// Of one picture.
    pub max_pixels: u64,
    /// Of each file that ffmpeg writes.
    pub max_file_bytes: u64,
    /// `None` for a job that accepts recordings of any length and frame rate, because it needs only
    /// one picture.
    pub playback: Option<PlaybackLimits>,
}

/// Limits for the recordings that can be played from start to end.
#[derive(Clone, Copy, Debug)]
pub struct PlaybackLimits {
    pub max_duration: Duration,
    /// In frames per second.
    pub max_frame_rate: u32,
}

/// The file of a job in its directory.
pub const INPUT: &str = "input";
/// The empty directory for the products, next to it.
pub const OUTPUT: &str = "output";

/// The filters that show a transparent picture on white. They multiply its negative with the
/// transparency.
const ON_WHITE: &str = ",format=gbrap,negate,premultiply=inplace=1,negate,format=gbrp";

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
    /// The file has no picture or no sound, and the job needs it.
    #[error("{0}")]
    MissingTrack(String),
    /// ffmpeg gave up on the file.
    #[error("{0}")]
    Failed(String),
    /// ffmpeg ran out of time, memory or threads, or was killed, which can depend on the node.
    #[error("{0}")]
    Stopped(String),
    /// Not the fault of the file.
    #[error("ffmpeg could not do its work: {0}")]
    Environment(#[from] io::Error),
}

/// Products that can be stored in any order. A playlist must not appear before the files it
/// names, so they are in an earlier stage.
pub type Stage = Vec<Product>;

/// A file that a job made.
#[derive(Clone, Debug, PartialEq)]
pub struct Product {
    /// Relative to [`OUTPUT`], and the end of the bucket key.
    pub name: String,
    pub content_type: &'static str,
    /// `None` for a segment of a stream, which is stored but not listed.
    pub media: Option<Media>,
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
pub async fn examine(source: Source<'_>) -> Result<Contents, MediaError> {
    probe::examine(source).await
}

/// Runs a job on a file in which [`examine`] found `contents`. Returns the stages in the order
/// in which to store them.
pub async fn produce(
    spec: &JobSpec,
    source: Source<'_>,
    contents: &Contents,
) -> Result<Vec<Stage>, MediaError> {
    let products = match spec {
        JobSpec::Thumbnail {
            format,
            sizes,
            fit,
            quality,
        } => {
            let quality = quality.unwrap_or_default();
            image::thumbnails(source, contents, *format, quality, sizes, *fit).await
        }
        JobSpec::Convert { format, quality } => match *format {
            OutputFormat::Image(format) => {
                let quality = quality.unwrap_or_default();
                image::convert(source, contents, format, quality).await
            }
            OutputFormat::Video(format) => video::convert(source, contents, format).await,
            OutputFormat::Audio(format) => audio::convert(source, contents, format).await,
        },
        JobSpec::Hls { resolutions } => return hls::convert(source, contents, resolutions).await,
        JobSpec::Probe {} => {
            probe::check(source, contents).await?;
            return Ok(Vec::new());
        }
    };
    Ok(vec![products?])
}
