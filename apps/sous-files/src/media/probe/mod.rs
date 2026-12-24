//! Finds out what a file holds.

mod answer;
mod image;
mod recording;

use std::ffi::OsString;

use answer::Answer;

use super::{
    INPUT, InputFormat, InputKind, MediaError, PlaybackLimits, Source,
    format::IMAGE_DEMUXER,
    process::{self, Tool, split},
};
use crate::model::Media;

/// The options that only a recent ffprobe knows.
pub const NEWEST_OPTIONS: [&str; 4] = ["-c:v", "png", "-show_entries", image::HEIF_ENTRIES];

/// What a file holds.
#[derive(Debug, PartialEq)]
pub struct Contents {
    /// An image, an animation or a video. `None` when there is only sound.
    pub picture: Option<Picture>,
    /// `None` when there is no sound.
    pub sound: Option<Sound>,
    /// In seconds. `None` for a still image.
    pub duration: Option<f64>,
}

/// The track of sound that conversions use.
#[derive(Debug, PartialEq)]
pub struct Sound {
    /// Its number among all tracks of the file.
    pub track: usize,
    /// Empty when ffprobe does not know it.
    pub codec: String,
}

/// Everything a conversion has to know about the picture in a file.
#[derive(Debug, PartialEq)]
pub struct Picture {
    /// The start of a filter graph, which joins the tiles and the transparency of the
    /// picture, makes its pixels square, and turns it upright.
    pub filters: String,
    /// The input options that `filters` need.
    pub options: Vec<String>,
    /// As displayed.
    pub width: u32,
    pub height: u32,
    pub has_alpha: bool,
    pub colors: Colors,
    /// `None` for a still image.
    pub motion: Option<Motion>,
}

/// How a picture moves.
#[derive(Debug, PartialEq)]
pub struct Motion {
    pub codec: String,
    /// The average number of frames in a second.
    pub frame_rate: f64,
    /// The rate for a video that is made of it, where ffmpeg would choose a wrong one.
    pub output_frame_rate: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Colors {
    /// sRGB, or not known to be anything else.
    Srgb,
    /// Described by an ICC profile.
    Profile,
    /// Named by the code points of a video standard, such as Display P3 or HDR.
    CodePoints,
}

impl Picture {
    pub fn output_frame_rate(&self) -> Option<f64> {
        self.motion.as_ref()?.output_frame_rate
    }
}

impl Contents {
    fn still(picture: Picture) -> Self {
        Self {
            picture: Some(picture),
            sound: None,
            duration: None,
        }
    }

    pub fn media(&self) -> Media {
        let picture = self.picture.as_ref();
        let motion = picture.and_then(|picture| picture.motion.as_ref());
        let audio_codec = self.sound.as_ref().map(|sound| sound.codec.clone());
        Media {
            width: picture.map(|picture| picture.width),
            height: picture.map(|picture| picture.height),
            duration_seconds: self.duration,
            video_codec: motion.map(|motion| motion.codec.clone()),
            audio_codec: audio_codec.filter(|codec| !codec.is_empty()),
        }
    }

    pub fn picture(&self) -> Result<&Picture, MediaError> {
        let picture = self.picture.as_ref();
        picture.ok_or_else(|| MediaError::MissingTrack("the file has no picture".to_owned()))
    }

    pub fn sound(&self) -> Result<&Sound, MediaError> {
        let sound = self.sound.as_ref();
        sound.ok_or_else(|| MediaError::MissingTrack("the file has no sound".to_owned()))
    }
}

pub async fn examine(source: Source<'_>) -> Result<Contents, MediaError> {
    let contents = match source.format.kind() {
        InputKind::Still | InputKind::Animation => image::examine(source).await?,
        InputKind::Video | InputKind::Audio => recording::examine(source).await?,
    };
    if let Some(picture) = &contents.picture {
        if picture.width == 0 || picture.height == 0 {
            return Err(invalid(source.format));
        }
        check_pixels((picture.width, picture.height), source)?;
    }
    if let Some(limits) = source.limits.playback {
        check_playback(&contents, limits)?;
    }
    Ok(contents)
}

/// Asks ffprobe for some entries of its answer.
async fn ask(source: Source<'_>, entries: &str, options: &[&str]) -> Result<Answer, MediaError> {
    let mut arguments = input_arguments(source, 1);
    arguments.extend(options.iter().map(OsString::from));
    arguments.extend(["-of", "json", "-show_entries", entries].map(OsString::from));
    let answer = process::run(Tool::Ffprobe, &arguments, source)
        .await
        .map_err(|error| damaged(error, source.format))?;
    serde_json::from_slice(&answer)
        .map_err(|_| MediaError::Failed("ffprobe gave an unknown answer".to_owned()))
}

/// Tells whether the file is the reason why a job failed, by decoding only one picture.
/// ffprobe has read only the headers of HEIF files and videos.
pub async fn check_picture(source: Source<'_>, picture: &Picture) -> Result<(), MediaError> {
    let mut arguments = picture_arguments(source, picture);
    arguments.extend(["-filter_complex", &picture.filters].map(OsString::from));
    arguments.extend(split("-frames:v 1 -f null -"));
    process::run(Tool::Ffmpeg, &arguments, source)
        .await
        .map(|_| ())
        .map_err(|error| damaged(error, source.format))
}

/// The options to read one picture with ffmpeg, which fails when it cannot.
pub fn picture_arguments(source: Source<'_>, picture: &Picture) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec!["-nostdin".into()];
    if source.format.kind() == InputKind::Video {
        arguments.extend(split("-abort_on empty_output"));
    } else {
        // One wrong frame does not spoil a video, but a photo.
        arguments.push("-xerror".into());
    }
    arguments.extend(picture.options.iter().map(OsString::from));
    arguments.extend(input_arguments(source, 1));
    arguments
}

/// The options that select and limit an input, for ffmpeg and ffprobe. Every decoder gets this
/// many threads.
pub fn input_arguments(source: Source<'_>, threads: u32) -> Vec<OsString> {
    let demuxer = source.format.demuxer();
    let decoders = source.format.decoders();
    let max_pixels = source.limits.max_pixels.to_string();
    let threads = threads.to_string();
    let error_detection = match source.format.kind() {
        // Only for decoders: many cameras write metadata that is slightly wrong.
        InputKind::Still | InputKind::Animation => "explode",
        // One wrong frame does not spoil a recording.
        InputKind::Video | InputKind::Audio => "0",
    };
    let mut arguments = vec![
        "-v",
        "error",
        "-threads",
        &threads,
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        demuxer,
        "-codec_whitelist",
        decoders,
        "-err_detect:v",
        error_detection,
        "-max_pixels",
        &max_pixels,
        "-f",
        demuxer,
    ];
    if demuxer == IMAGE_DEMUXER {
        // The name of the file is not a pattern, and does not say the format.
        arguments.extend(["-pattern_type", "none", "-c:v", decoders]);
    }
    arguments.extend(["-i", INPUT]);
    arguments.into_iter().map(OsString::from).collect()
}

fn check_pixels((width, height): (u32, u32), source: Source<'_>) -> Result<(), MediaError> {
    let max_pixels = source.limits.max_pixels;
    if u64::from(width) * u64::from(height) > max_pixels {
        let name = match source.format.kind() {
            InputKind::Video => "video",
            _ => "image",
        };
        return Err(MediaError::LimitExceeded(format!(
            "the {name} has {width}x{height} pixels, more than the allowed {max_pixels}"
        )));
    }
    Ok(())
}

fn check_playback(contents: &Contents, limits: PlaybackLimits) -> Result<(), MediaError> {
    let max_seconds = limits.max_duration.as_secs();
    let max_frame_rate = limits.max_frame_rate;
    if let Some(seconds) = contents.duration
        && seconds > limits.max_duration.as_secs_f64()
    {
        return Err(MediaError::LimitExceeded(format!(
            "the file plays for {seconds:.1} seconds, more than the allowed {max_seconds}"
        )));
    }
    let motion = contents.picture.as_ref().and_then(|p| p.motion.as_ref());
    if let Some(Motion { frame_rate, .. }) = motion
        && is_too_fast(*frame_rate, limits)
    {
        return Err(MediaError::LimitExceeded(format!(
            "the video has {frame_rate:.1} frames per second, more than the allowed {max_frame_rate}"
        )));
    }
    Ok(())
}

fn is_too_fast(frame_rate: f64, limits: PlaybackLimits) -> bool {
    // Cameras do not hit the rate they are set to exactly.
    const TOLERANCE: f64 = 0.5;
    frame_rate > f64::from(limits.max_frame_rate) + TOLERANCE
}

fn invalid(format: InputFormat) -> MediaError {
    let animated = if format == InputFormat::Webp {
        " animated,"
    } else {
        ""
    };
    MediaError::InvalidFile(format!(
        "the file is damaged,{animated} or not in the {} format",
        format.name()
    ))
}

/// ffmpeg fails to read a file whose format is right only when it is damaged.
fn damaged(error: MediaError, format: InputFormat) -> MediaError {
    match error {
        MediaError::Failed(_) => invalid(format),
        error => error,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::media::{
        Limits,
        testing::{LIMITS, contents, source, video},
    };

    #[test]
    fn a_missing_track_is_an_error() {
        let contents = Contents {
            picture: None,
            sound: None,
            ..contents()
        };
        for error in [
            contents.picture().unwrap_err(),
            contents.sound().unwrap_err(),
        ] {
            assert!(matches!(error, MediaError::MissingTrack(_)), "{error:?}");
        }
    }

    #[test]
    fn only_a_failure_of_ffmpeg_means_a_damaged_file() {
        let text = String::new;
        let of = |error| damaged(error, InputFormat::Png);
        assert!(matches!(
            of(MediaError::Failed(text())),
            MediaError::InvalidFile(_)
        ));
        assert!(matches!(
            of(MediaError::Stopped(text())),
            MediaError::Stopped(_)
        ));
    }

    #[test]
    fn limits_the_pixels() {
        let video = source(Limits {
            max_pixels: 100,
            ..LIMITS
        });
        let image = Source {
            format: InputFormat::Png,
            ..video
        };
        assert!(check_pixels((10, 10), image).is_ok());
        let error = check_pixels((101, 1), image).unwrap_err();
        assert!(matches!(error, MediaError::LimitExceeded(_)));
        assert_eq!(
            error.to_string(),
            "the image has 101x1 pixels, more than the allowed 100"
        );
        assert!(check_pixels((u32::MAX, u32::MAX), image).is_err());
        let error = check_pixels((101, 1), video).unwrap_err();
        assert!(error.to_string().starts_with("the video has 101x1"));
    }

    #[test]
    fn limits_the_duration_and_the_frame_rate() {
        let limits = PlaybackLimits {
            max_duration: Duration::from_secs(10),
            max_frame_rate: 60,
        };
        let check = |seconds, frame_rate| {
            let contents = Contents {
                picture: Some(video(1, 1, frame_rate)),
                duration: Some(seconds),
                ..contents()
            };
            let result = check_playback(&contents, limits);
            result.map_err(|error| match error {
                MediaError::LimitExceeded(message) => message,
                error => panic!("{error:?}"),
            })
        };
        assert_eq!(check(10.0, 60.0), Ok(()));
        assert_eq!(check(1.0, 60.4), Ok(()));
        assert_eq!(
            check(10.2, 30.0).unwrap_err(),
            "the file plays for 10.2 seconds, more than the allowed 10"
        );
        assert_eq!(
            check(1.0, 119.88).unwrap_err(),
            "the video has 119.9 frames per second, more than the allowed 60"
        );
    }

    #[test]
    fn only_a_photo_is_spoiled_by_one_error() {
        let is_strict = |format| {
            let source = Source {
                format,
                ..source(LIMITS)
            };
            let arguments = picture_arguments(source, &video(1, 1, 30.0));
            arguments.contains(&"-xerror".into())
        };
        assert!(is_strict(InputFormat::Heic));
        assert!(!is_strict(InputFormat::Mp4));
    }
}
