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

/// The most pixels that ffmpeg has a number for. For finding out the size of a picture: with less,
/// ffprobe cannot tell that of a larger one.
const ANY_SIZE: u64 = i32::MAX as u64;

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
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    /// The start of a filter graph, which joins the tiles and the transparency of the
    /// picture, makes its pixels square, and turns it upright.
    pub filters: String,
    /// The input options that `filters` need.
    pub options: Vec<String>,
    /// As displayed.
    pub width: u32,
    pub height: u32,
    /// The sizes in which decoders give the picture, or a tile of it, and its transparency.
    pub decoded_sizes: Vec<(u32, u32)>,
    /// The sizes of what ffmpeg joins from tiles, before it crops that to the picture.
    pub canvas_sizes: Vec<(u32, u32)>,
    pub has_alpha: bool,
    pub colors: Colors,
    /// `None` for a still image.
    pub motion: Option<Motion>,
}

impl Picture {
    /// The `filters` for only the first picture of an input with [`picture_arguments`].
    ///
    /// `trim` comes before all others, because most filters fail when the next picture has another
    /// size. `-frames:v 1` would keep the decoded picture and all steps of the filters in memory
    /// until the encoders are done.
    pub fn first_picture_filters(&self) -> String {
        self.filters.replace("]null", "]trim=end_frame=1")
    }
}

/// How a picture moves.
#[derive(Clone, Debug, PartialEq)]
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
        check_sizes(picture, source)?;
    }
    if let Some(limits) = source.limits.playback {
        check_playback(&contents, limits)?;
    }
    Ok(contents)
}

/// Asks ffprobe for some entries of its answer.
async fn ask(
    source: Source<'_>,
    max_pixels: u64,
    entries: &str,
    options: &[&str],
) -> Result<Answer, MediaError> {
    let mut arguments = input_arguments(source, max_pixels, 1);
    arguments.extend(options.iter().map(OsString::from));
    arguments.extend(["-of", "json", "-show_entries", entries].map(OsString::from));
    let answer = process::run(Tool::Ffprobe, &arguments, source)
        .await
        .map_err(|error| damaged(error, source.format))?;
    serde_json::from_slice(&answer)
        .map_err(|_| MediaError::Failed("ffprobe gave an unknown answer".to_owned()))
}

/// Finds damage that [`examine`] does not see, by decoding one picture, or a little sound when
/// there is no picture. A video without readable sound can still be converted.
pub async fn check(source: Source<'_>, contents: &Contents) -> Result<(), MediaError> {
    match (&contents.picture, &contents.sound) {
        // ffprobe has decoded the other images already.
        (Some(picture), _)
            if source.format.kind() == InputKind::Video || source.format.is_heif() =>
        {
            check_picture(source, picture).await
        }
        (None, Some(sound)) => check_sound(source, sound).await,
        _ => Ok(()),
    }
}

/// Lets ffmpeg skip what it cannot decode at the start of a recording, such as pictures before the
/// first key frame, and fail only when it can decode nothing.
const SKIP_DAMAGED_START: &str = "-abort_on empty_output -max_error_rate 1";

/// Tells whether the file is the reason why a job failed, by decoding only one picture.
/// Of HEIF files and videos, ffprobe has read little more than the headers, and it does not say
/// when it could not decode a frame.
pub async fn check_picture(source: Source<'_>, picture: &Picture) -> Result<(), MediaError> {
    let mut arguments = picture_arguments(source, picture);
    arguments.extend(["-filter_complex", &picture.first_picture_filters()].map(OsString::from));
    // Without `-an`, ffmpeg would also decode the default sound, and fail when it may not.
    arguments.extend(split("-an -frames:v 1 -f null -"));
    decode(source, &arguments).await
}

async fn check_sound(source: Source<'_>, sound: &Sound) -> Result<(), MediaError> {
    let mut arguments = split(&format!("-nostdin {SKIP_DAMAGED_START}"));
    arguments.extend(input_arguments(source, source.limits.max_pixels, 1));
    arguments.extend(split(&format!(
        "-map 0:{} -frames:a 1 -f null -",
        sound.track
    )));
    decode(source, &arguments).await
}

/// Runs ffmpeg only to see whether it can read the file.
async fn decode(source: Source<'_>, arguments: &[OsString]) -> Result<(), MediaError> {
    process::run(Tool::Ffmpeg, arguments, source)
        .await
        .map(|_| ())
        .map_err(|error| damaged(error, source.format))
}

/// The options to read one picture with ffmpeg, which fails when it cannot.
pub fn picture_arguments(source: Source<'_>, picture: &Picture) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec!["-nostdin".into()];
    if source.format.kind() == InputKind::Video {
        arguments.extend(split(SKIP_DAMAGED_START));
    } else {
        // One wrong frame does not spoil a video, but a photo.
        arguments.push("-xerror".into());
    }
    // Otherwise ffmpeg starts the filters again when a picture has another size, and `trim` lets
    // that one through too.
    arguments.extend(split("-reinit_filter 0"));
    arguments.extend(picture.options.iter().map(OsString::from));
    arguments.extend(input_arguments(
        source,
        decoder_limit(&picture.decoded_sizes, source),
        1,
    ));
    arguments
}

/// The `max_pixels` with which ffmpeg decodes pictures of these sizes, which [`check_sizes`] has
/// accepted. ffmpeg rounds the width up before it compares, so near the limit it needs more.
///
/// A file can lie about its size, so this is never more than an eighth above the limit. That is
/// enough for the rounding of every width from 504. ffmpeg can still refuse a narrower picture near
/// the limit, which is then very tall unless the limit is low.
pub fn decoder_limit(sizes: &[(u32, u32)], source: Source<'_>) -> u64 {
    /// The largest `STRIDE_ALIGN` of ffmpeg, which it has on amd64. On arm64 it is 16.
    const WIDTH_STEP: u64 = 64;
    let rounded = |&(width, height): &(u32, u32)| {
        u64::from(width).next_multiple_of(WIDTH_STEP) * u64::from(height)
    };
    let needed = sizes.iter().map(rounded).max().unwrap_or_default();
    let limit = source.limits.max_pixels;
    // Not less than the limit, because for a small MPEG-4 video ffmpeg also compares a buffer that
    // is larger than the picture.
    needed
        .clamp(limit, limit.saturating_add(limit / 8))
        .min(ANY_SIZE)
}

/// The options that select and limit an input, for ffmpeg and ffprobe. Every decoder gets this
/// many threads.
pub fn input_arguments(source: Source<'_>, max_pixels: u64, threads: u32) -> Vec<OsString> {
    let demuxer = source.format.demuxer();
    let decoders = source.format.decoders();
    let max_pixels = max_pixels.to_string();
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

/// The canvas that tiles may always cover, because they do not shrink with the limit. Most have 512
/// pixels on each side. They cover more than this and more than twice the picture only when one of
/// its sides is over 7 times as long as the other.
const SMALL_CANVAS_PIXELS: u64 = 1 << 22;

/// Also checks what is not displayed: a file can crop a small picture out of a huge one.
fn check_sizes(picture: &Picture, source: Source<'_>) -> Result<(), MediaError> {
    check_pixels((picture.width, picture.height), source)?;
    for &size in &picture.decoded_sizes {
        check_pixels(size, source)?;
    }
    // The last tiles of a photo extend beyond it, so a canvas may be larger than the limit.
    let max_canvas_pixels = source.limits.max_pixels.saturating_mul(2);
    let max_canvas_pixels = max_canvas_pixels.max(SMALL_CANVAS_PIXELS);
    for &size in &picture.canvas_sizes {
        if pixels(size) > max_canvas_pixels {
            check_pixels(size, source)?;
        }
    }
    Ok(())
}

fn pixels((width, height): (u32, u32)) -> u64 {
    u64::from(width) * u64::from(height)
}

fn check_pixels((width, height): (u32, u32), source: Source<'_>) -> Result<(), MediaError> {
    let max_pixels = source.limits.max_pixels;
    if pixels((width, height)) > max_pixels {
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
    fn limits_what_a_small_picture_is_cropped_from() {
        let check = |max_pixels, (width, height), decoded_size, canvas_sizes: &[(u32, u32)]| {
            let source = source(Limits {
                max_pixels,
                ..LIMITS
            });
            let picture = Picture {
                decoded_sizes: vec![(2, 2), decoded_size],
                canvas_sizes: canvas_sizes.to_vec(),
                ..video(width, height, 30.0)
            };
            check_sizes(&picture, source).map_err(|error| error.to_string())
        };
        let refused = |size, limit| {
            Err(format!(
                "the video has {size} pixels, more than the allowed {limit}"
            ))
        };
        assert_eq!(check(100, (2, 2), (10, 10), &[]), Ok(()));
        assert_eq!(check(100, (2, 2), (101, 1), &[]), refused("101x1", 100));

        // As macOS stores photos just below the limit.
        let tile = (512, 512);
        assert_eq!(check(1_000_000, (1949, 513), tile, &[(2048, 1024)]), Ok(()));
        let tile = (1024, 832);
        assert_eq!(
            check(50_000_000, (8660, 5772), tile, &[(9216, 5824)]),
            Ok(())
        );
        assert_eq!(
            check(1_000_000, (2, 2), (512, 512), &[(2, 2), (2560, 2048)]),
            refused("2560x2048", 1_000_000)
        );
        assert_eq!(
            check(50_000_000, (2, 2), (512, 512), &[(10_240, 10_240)]),
            refused("10240x10240", 50_000_000)
        );
    }

    #[test]
    fn ffmpeg_gets_room_for_the_rounding_of_a_width() {
        let limit = |max_pixels, sizes: &[(u32, u32)]| {
            let limits = Limits {
                max_pixels,
                ..LIMITS
            };
            decoder_limit(sizes, source(limits))
        };
        // 8704x5772
        assert_eq!(limit(50_000_000, &[(8660, 5772)]), 50_239_488);
        // The transparency can have another size.
        assert_eq!(limit(57_600, &[(64, 64), (180, 320)]), 61_440);
        // A smaller picture needs no room, and neither does a width that is a multiple of 64.
        assert_eq!(limit(50_000_000, &[(4033, 3024)]), 50_000_000);
        assert_eq!(limit(2_073_600, &[(1920, 1080)]), 2_073_600);
        assert_eq!(limit(100, &[]), 100);
        // The rounding would allow a picture 64 times as large.
        assert_eq!(limit(50_000_000, &[(1, 33_554_431)]), 56_250_000);
        assert_eq!(limit(8_912_896, &[(16, 550_000)]), 10_027_008);
        assert_eq!(limit(u32::MAX.into(), &[(u32::MAX, 1)]), ANY_SIZE);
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
        let has = |format, option: &str| {
            let source = Source {
                format,
                ..source(LIMITS)
            };
            let arguments = picture_arguments(source, &video(1, 1, 30.0));
            arguments.contains(&option.into())
        };
        for (option, of_photo) in [("-xerror", true), ("-max_error_rate", false)] {
            assert_eq!(has(InputFormat::Heic, option), of_photo, "{option}");
            assert_eq!(has(InputFormat::Mp4, option), !of_photo, "{option}");
        }
    }

    #[test]
    fn stops_every_input_after_the_first_picture() {
        let picture = Picture {
            filters: "[0:g:0]null,crop=9:9:0:0[color];[0:1]null[alpha];[color][alpha]alphamerge"
                .to_owned(),
            ..video(1, 1, 30.0)
        };
        assert_eq!(
            picture.first_picture_filters(),
            "[0:g:0]trim=end_frame=1,crop=9:9:0:0[color];[0:1]trim=end_frame=1[alpha];\
            [color][alpha]alphamerge"
        );
    }
}
