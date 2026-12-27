//! The formats sous-files reads and writes, and which conversions between them exist.

use serde::{Deserialize, Serialize};

use crate::{content_type, recipes::JobSpec};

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
    Mp4,
    Mov,
    Webm,
    Mkv,
    Mp3,
    M4a,
    Opus,
    Flac,
    Wav,
}

/// What a file holds as far as conversions are concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputKind {
    Still,
    Animation,
    Video,
    Audio,
}

impl InputFormat {
    pub const ALL: [Self; 15] = [
        Self::Jpeg,
        Self::Png,
        Self::Webp,
        Self::Avif,
        Self::Heic,
        Self::Gif,
        Self::Mp4,
        Self::Mov,
        Self::Webm,
        Self::Mkv,
        Self::Mp3,
        Self::M4a,
        Self::Opus,
        Self::Flac,
        Self::Wav,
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
            Self::Mp4 => &["video/mp4"],
            Self::Mov => &["video/quicktime"],
            Self::Webm => &["video/webm"],
            Self::Mkv => &["video/x-matroska", "video/matroska"],
            Self::Mp3 => &["audio/mpeg", "audio/mp3"],
            Self::M4a => &["audio/mp4", "audio/m4a", "audio/x-m4a"],
            Self::Opus => &["audio/ogg", "audio/opus"],
            Self::Flac => &["audio/flac", "audio/x-flac"],
            Self::Wav => &["audio/wav", "audio/x-wav", "audio/wave", "audio/vnd.wave"],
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
            Self::Mp4 => "MP4",
            Self::Mov => "MOV",
            Self::Webm => "WebM",
            Self::Mkv => "MKV",
            Self::Mp3 => "MP3",
            Self::M4a => "M4A",
            Self::Opus => "Opus",
            Self::Flac => "FLAC",
            Self::Wav => "WAV",
        }
    }

    pub fn kind(self) -> InputKind {
        match self {
            Self::Jpeg | Self::Png | Self::Webp | Self::Avif | Self::Heic => InputKind::Still,
            Self::Gif => InputKind::Animation,
            Self::Mp4 | Self::Mov | Self::Webm | Self::Mkv => InputKind::Video,
            Self::Mp3 | Self::M4a | Self::Opus | Self::Flac | Self::Wav => InputKind::Audio,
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
            Self::Avif | Self::Heic | Self::Mp4 | Self::Mov | Self::M4a => "mov",
            Self::Gif => "gif",
            Self::Webm | Self::Mkv => "matroska",
            Self::Mp3 => "mp3",
            Self::Opus => "ogg",
            Self::Flac => "flac",
            Self::Wav => "wav",
        }
    }

    /// The only decoders with which ffmpeg may convert a file, separated by commas.
    pub fn decoders(self) -> &'static str {
        match self {
            Self::Jpeg => "mjpeg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Avif => "libdav1d",
            // `image/heif` may also hold AV1.
            Self::Heic => "hevc,libdav1d",
            Self::Gif => "gif",
            // Phones, cameras, and editors with ProRes, DNxHR or Motion JPEG. A file with one
            // extension often has the content type of the other.
            Self::Mp4 | Self::Mov => {
                "h264,hevc,libdav1d,vp9,mpeg4,h263,prores,dnxhd,mjpeg,\
                aac,alac,mp3float,opus,flac,ac3,eac3,\
                pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be,\
                pcm_f32le,pcm_f32be,pcm_f64le,pcm_f64be,pcm_u8,pcm_s8,pcm_alaw,pcm_mulaw"
            }
            // Browsers also record H.264, AAC and PCM into it.
            Self::Webm => "vp8,vp9,libdav1d,h264,hevc,opus,vorbis,aac,pcm_f32le",
            // Also the recordings of security cameras, which often have A-law or µ-law.
            Self::Mkv => {
                "h264,hevc,libdav1d,vp8,vp9,mpeg4,prores,mjpeg,\
                aac,alac,mp3float,opus,vorbis,flac,ac3,eac3,\
                pcm_u8,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be,\
                pcm_f32le,pcm_f64le,pcm_alaw,pcm_mulaw"
            }
            Self::Mp3 => "mp3float",
            Self::M4a => "aac,alac,opus,flac,ac3,eac3",
            Self::Opus => "opus,vorbis",
            Self::Flac => "flac",
            Self::Wav => {
                "pcm_u8,pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le,pcm_f64le,pcm_alaw,pcm_mulaw"
            }
        }
    }

    /// The decoders of all formats together.
    pub fn all_decoders() -> String {
        Self::ALL.map(Self::decoders).join(",")
    }

    /// Whether one of the decoders reads a codec, given by the name that ffprobe has for it.
    pub fn decodes(self, codec: &str) -> bool {
        let decoder = match codec {
            "av1" => "libdav1d",
            "mp3" => "mp3float",
            codec => codec,
        };
        self.decoders().split(',').any(|name| name == decoder)
    }

    pub fn supports(self, spec: &JobSpec) -> bool {
        use InputKind::{Animation, Audio, Still, Video};

        match spec {
            JobSpec::Thumbnail { .. }
            | JobSpec::Convert {
                format: OutputFormat::Image(_),
                ..
            } => matches!(self.kind(), Still | Animation | Video),
            JobSpec::Convert {
                format: OutputFormat::Video(_),
                ..
            } => matches!(self.kind(), Animation | Video),
            JobSpec::Convert {
                format: OutputFormat::Audio(_),
                ..
            } => matches!(self.kind(), Video | Audio),
            JobSpec::Hls { .. } => self.kind() == Video,
            JobSpec::Probe {} => true,
        }
    }
}

/// A format that a job can convert to. Configuration and stored jobs have one flat name.
// Problems of the configuration show only what follows `, expected ` in `expecting`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "invalid, expected jpeg, png, webp, avif, mp4, webm, mp3, aac, opus, flac or wav"
)]
pub enum OutputFormat {
    Image(ImageFormat),
    Video(VideoFormat),
    Audio(AudioFormat),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Jpeg,
    Png,
    Webp,
    Avif,
}

/// What a thumbnail shows of the picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    /// All of it. The size limits the longer side.
    #[default]
    Contain,
    /// The largest square in its center. The size limits both sides.
    Cover,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoFormat {
    Mp4,
    Webm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioFormat {
    Mp3,
    Aac,
    Opus,
    Flac,
    Wav,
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

    /// Whether its files can have more or less quality.
    pub fn is_lossy(self) -> bool {
        self != Self::Png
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

impl Fit {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl VideoFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Mp4 => "video/mp4",
            Self::Webm => "video/webm",
        }
    }
}

impl AudioFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Aac => "m4a",
            Self::Opus => "opus",
            Self::Flac => "flac",
            Self::Wav => "wav",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Aac => "audio/mp4",
            Self::Opus => "audio/ogg",
            Self::Flac => "audio/flac",
            Self::Wav => "audio/wav",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_the_documented_conversions() {
        let convert = |format| JobSpec::Convert {
            format,
            quality: None,
        };
        let specs = [
            JobSpec::Thumbnail {
                format: ImageFormat::Webp,
                sizes: vec![320],
                fit: Fit::Contain,
                quality: None,
            },
            convert(OutputFormat::Image(ImageFormat::Png)),
            convert(OutputFormat::Video(VideoFormat::Mp4)),
            convert(OutputFormat::Audio(AudioFormat::Mp3)),
            JobSpec::Hls {
                resolutions: vec![720],
            },
            JobSpec::Probe {},
        ];
        for format in InputFormat::ALL {
            let expected = match format.kind() {
                InputKind::Still => [true, true, false, false, false, true],
                InputKind::Animation => [true, true, true, false, false, true],
                InputKind::Video => [true; 6],
                InputKind::Audio => [false, false, false, true, false, true],
            };
            let supported = specs.each_ref().map(|spec| format.supports(spec));
            assert_eq!(supported, expected, "{format:?}");
        }
    }

    #[test]
    fn knows_the_codecs_of_each_format() {
        use InputFormat::{M4a, Mkv, Mov, Mp3, Webm};
        for (format, codec, is_decoded) in [
            (Mov, "hevc", true),
            (Mov, "prores", true),
            (Mov, "vp8", false),
            (Webm, "av1", true),
            (Webm, "prores", false),
            (Mkv, "eac3", true),
            (Mkv, "dts", false),
            (Mp3, "mp3", true),
            (Mp3, "mp2", false),
            (M4a, "mjpeg", false),
            (M4a, "", false),
        ] {
            assert_eq!(format.decodes(codec), is_decoded, "{format:?} {codec}");
        }
    }

    #[test]
    fn a_content_type_stands_for_one_format() {
        for format in InputFormat::ALL {
            for content_type in format.content_types() {
                assert_eq!(InputFormat::of(content_type), Some(format));
            }
        }
        assert_eq!(InputFormat::of("image/svg+xml"), None);
    }
}
