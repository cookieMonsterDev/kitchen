//! The formats sous-files reads and writes, and which conversions between them exist.

use serde::{Deserialize, Serialize};

use crate::{content_type, model::JobClass, recipes::JobSpec};

/// Takes the file as one image. The demuxers for single formats would take what follows the
/// image for another one, and fail when that is damaged.
pub const IMAGE_DEMUXER: &str = "image2";

/// A format a job can read, chosen by the content type of the upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputFormat {
    Jpeg,
    Png,
    Webp,
    Avif,
    Heic,
    Gif,
}

impl InputFormat {
    pub const ALL: [Self; 6] = [
        Self::Jpeg,
        Self::Png,
        Self::Webp,
        Self::Avif,
        Self::Heic,
        Self::Gif,
    ];

    /// Returns `None` for a content type that cannot be processed.
    pub fn of(content_type: &str) -> Option<Self> {
        let essence = content_type::essence(content_type)?;
        Self::ALL
            .into_iter()
            .find(|format| format.content_types().contains(&essence.as_str()))
    }

    pub fn content_types(self) -> &'static [&'static str] {
        match self {
            Self::Jpeg => &["image/jpeg"],
            Self::Png => &["image/png"],
            Self::Webp => &["image/webp"],
            Self::Avif => &["image/avif"],
            Self::Heic => &["image/heic", "image/heif"],
            Self::Gif => &["image/gif"],
        }
    }

    /// For messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
            Self::Webp => "WebP",
            Self::Avif => "AVIF",
            Self::Heic => "HEIC",
            Self::Gif => "GIF",
        }
    }

    /// Whether the format is one of the HEIF family, which ffmpeg reads like a video file.
    pub fn is_heif(self) -> bool {
        matches!(self, Self::Avif | Self::Heic)
    }

    /// What ffmpeg calls the container.
    pub fn demuxer(self) -> &'static str {
        match self {
            Self::Jpeg | Self::Png | Self::Webp => IMAGE_DEMUXER,
            Self::Avif | Self::Heic => "mov",
            Self::Gif => "gif",
        }
    }

    /// The only decoders of ffmpeg that a file may start, separated by commas.
    pub fn decoders(self) -> &'static str {
        match self {
            Self::Jpeg => "mjpeg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Avif => "libdav1d",
            // `image/heif` may also hold AV1.
            Self::Heic => "hevc,libdav1d",
            Self::Gif => "gif",
        }
    }

    pub fn supports(self, spec: &JobSpec) -> bool {
        match (self, spec) {
            (
                Self::Jpeg | Self::Png | Self::Webp | Self::Avif | Self::Heic | Self::Gif,
                JobSpec::Thumbnail { .. } | JobSpec::Convert { .. },
            ) => true,
        }
    }

    pub fn class(self) -> JobClass {
        match self {
            Self::Jpeg | Self::Png | Self::Webp | Self::Avif | Self::Heic | Self::Gif => {
                JobClass::Image
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Jpeg,
    Png,
    Webp,
    Avif,
}

impl ImageFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Avif => "avif",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Webp => "image/webp",
            Self::Avif => "image/avif",
        }
    }

    /// The most pixels its files, or the encoder for them, can have on one side.
    pub fn max_side(self) -> u32 {
        match self {
            Self::Jpeg => 65_500,
            Self::Png => u32::MAX,
            Self::Webp => 16_383,
            Self::Avif => 65_535,
        }
    }
}
