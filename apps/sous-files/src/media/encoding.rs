//! What all conversions to video and sound have in common.

use std::ffi::OsString;

use super::{
    MediaError, ON_WHITE, OUTPUT, Source,
    probe::{self, Colors, Picture, Sound},
    process::{self, Tool, split},
};

/// For each decoder, encoder and filter graph. With one for each CPU, the memory that a video
/// needs would depend on the machine.
const THREADS: u32 = 4;

/// H.264 with constant quality, at a speed that a small server can bear.
pub const H264: &str = "-c:v libx264 -preset veryfast -crf 23";

pub const AAC: &str = "-c:a aac";
pub const OPUS: &str = "-c:a libopus";

/// Mono or stereo at a common sample rate, which every player supports. For encoders that lose
/// quality anyway.
pub const COMMON_SOUND: &str = "aformat=sample_rates=44100|48000:channel_layouts=mono|stereo";

/// Lets the sound of a video start with the picture, and fills its pauses with silence. Goes
/// before [`COMMON_SOUND`], because it cannot follow a choice of channels.
pub const FILL_PAUSES: &str = "aresample=async=1:first_pts=0,";

/// Makes the outputs that `options` describe, and returns the last report of ffmpeg. The source
/// is the first input, and `options` may start with others.
pub async fn run(
    source: Source<'_>,
    picture: Option<&Picture>,
    options: Vec<OsString>,
) -> Result<String, MediaError> {
    // A report every hour, because only the last one matters.
    let mut arguments = split("-nostdin -abort_on empty_output -progress - -stats_period 3600");
    if let Some(picture) = picture {
        arguments.extend(picture.options.iter().map(OsString::from));
    }
    arguments.extend(input_options(source, picture));
    arguments.extend(options);
    let reports = process::run(Tool::Ffmpeg, &arguments, source).await?;
    Ok(String::from_utf8_lossy(&reports).into_owned())
}

pub fn input_options(source: Source<'_>, picture: Option<&Picture>) -> Vec<OsString> {
    let sizes = picture.map_or([].as_slice(), |picture| &picture.decoded_sizes);
    probe::input_arguments(source, probe::decoder_limit(sizes, source), THREADS)
}

/// Rounds down to even sides, because colors are stored for blocks of 2x2 pixels.
pub fn even_size(width: u32, height: u32) -> (u32, u32) {
    let even = |side: u32| (side / 2 * 2).max(2);
    (even(width), even(height))
}

/// The options that every output needs. The metadata of a recording can tell who made it and
/// where.
pub fn output_options(source: Source<'_>) -> Vec<OsString> {
    let mut options = split(&format!(
        "-map_metadata -1 -map_chapters -1 -threads {THREADS}"
    ));
    if let Some(playback) = source.limits.playback {
        // The duration that a file declares can be wrong.
        let seconds = playback.max_duration.as_secs();
        options.extend(split(&format!("-t {seconds}")));
    }
    options
}

/// Turns the picture into the streams `video0`, `video1` and so on, one for each size.
/// `last_filters` start with a comma.
pub fn picture_options(
    picture: &Picture,
    sizes: &[(u32, u32)],
    last_filters: &str,
) -> Vec<OsString> {
    let mut options = split(&format!(
        "-filter_complex_threads {THREADS} -filter_complex"
    ));
    options.push(filter_graph(picture, sizes, last_filters).into());
    options
}

/// Every video gets 8 bits and the colors of BT.709, which every player can show.
fn filter_graph(picture: &Picture, sizes: &[(u32, u32)], last_filters: &str) -> String {
    let mut graph = picture.filters.clone();
    if picture.has_alpha {
        graph += ON_WHITE;
    }
    let (width, height) = sizes.iter().max().expect("a video has a size");
    graph += &format!(",scale={width}:{height}:out_color_matrix=bt709:out_range=tv");
    if picture.colors == Colors::CodePoints {
        graph += ":out_primaries=bt709:out_transfer=iec61966-2-1";
    }
    // The picture is upright already, and no longer has the brightness that the source names.
    graph += ",format=yuv420p,sidedata=mode=delete,setsar=1\
        ,setparams=range=tv:colorspace=bt709:color_primaries=bt709:color_trc=bt709";
    graph += last_filters;
    // `scale` passes on a picture that has the size already, so leaving it out for the largest
    // one, or `split` for the only one, saves no time.
    let copies: String = (0..sizes.len())
        .map(|index| format!("[copy{index}]"))
        .collect();
    graph += &format!(",split={}{copies}", sizes.len());
    for (index, (width, height)) in sizes.iter().enumerate() {
        graph += &format!(";[copy{index}]scale={width}:{height},setsar=1[video{index}]");
    }
    graph
}

/// Selects the sound for an encoder, which chooses its bit rate by the channels.
pub fn sound_options(sound: &Sound, first_filters: &str, encoder: &str) -> Vec<OsString> {
    split(&format!(
        "-map 0:{} -filter:a {first_filters}{COMMON_SOUND} {encoder}",
        sound.track
    ))
}

/// The bits per second up to which a video keeps its constant quality: 8 million in 1080p.
/// Larger pictures need fewer bits for each pixel, and so do shorter frames.
pub fn max_bit_rate((width, height): (u32, u32), picture: &Picture) -> f64 {
    let pixels = f64::from(width) * f64::from(height);
    let average = picture.motion.as_ref().map(|motion| motion.frame_rate);
    let frame_rate = picture.output_frame_rate().or(average).unwrap_or_default();
    150.0 * pixels.powf(0.75) * (frame_rate.max(30.0) / 30.0).sqrt()
}

/// Returns how many seconds a product plays. The source can be wrong about itself, and its
/// sound can be shorter than its picture.
pub async fn measure(source: Source<'_>, name: &str) -> Result<f64, MediaError> {
    let mut arguments =
        split("-v error -protocol_whitelist file -of csv=p=0 -show_entries format=duration");
    arguments.push(format!("{OUTPUT}/{name}").into());
    let answer = process::run(Tool::Ffprobe, &arguments, source).await?;
    read_duration(&String::from_utf8_lossy(&answer), source)
        .ok_or_else(|| MediaError::Failed("ffmpeg made a file without a valid duration".to_owned()))
}

/// Returns `None` for more than [`output_options`] allow, with a second for the last frame.
fn read_duration(answer: &str, source: Source<'_>) -> Option<f64> {
    let limit = source.limits.playback.map_or(f64::MAX, |playback| {
        playback.max_duration.as_secs_f64() + 1.0
    });
    let duration = answer.trim().parse().ok()?;
    (0.0..=limit).contains(&duration).then_some(duration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::testing::{LIMITS, sound, source, text, video};

    #[test]
    fn sizes_are_even() {
        for (size, expected) in [
            ((1920, 1080), (1920, 1080)),
            ((641, 361), (640, 360)),
            ((1, 3), (2, 2)),
        ] {
            assert_eq!(even_size(size.0, size.1), expected, "{size:?}");
        }
    }

    #[test]
    fn a_picture_is_scaled_once_to_the_largest_size() {
        assert_eq!(
            filter_graph(
                &video(1280, 720, 30.0),
                &[(640, 360), (1280, 720)],
                ",fps=30"
            ),
            "[0:0]null,scale=1280:720:out_color_matrix=bt709:out_range=tv\
            ,format=yuv420p,sidedata=mode=delete,setsar=1\
            ,setparams=range=tv:colorspace=bt709:color_primaries=bt709:color_trc=bt709\
            ,fps=30,split=2[copy0][copy1]\
            ;[copy0]scale=640:360,setsar=1[video0]\
            ;[copy1]scale=1280:720,setsar=1[video1]"
        );
    }

    #[test]
    fn transparency_is_put_on_white_and_other_colors_are_converted() {
        let graph = |has_alpha, colors| {
            let picture = Picture {
                has_alpha,
                colors,
                ..video(4, 4, 30.0)
            };
            filter_graph(&picture, &[(4, 4)], "")
        };
        let white = "negate,premultiply=inplace=1,negate";
        assert!(graph(true, Colors::Srgb).contains(white));
        assert!(!graph(false, Colors::Srgb).contains(white));
        let converted = ":out_primaries=bt709:out_transfer=iec61966-2-1";
        assert!(graph(false, Colors::CodePoints).contains(converted));
        assert!(!graph(false, Colors::Srgb).contains(converted));
    }

    #[test]
    fn pauses_are_filled_before_the_channels_are_chosen() {
        assert_eq!(
            text(&sound_options(&sound("ac3"), FILL_PAUSES, OPUS)),
            "-map 0:1 -filter:a aresample=async=1:first_pts=0\
            ,aformat=sample_rates=44100|48000:channel_layouts=mono|stereo -c:a libopus"
        );
    }

    #[test]
    fn the_limits_cut_every_output() {
        assert_eq!(
            text(&output_options(source(LIMITS))),
            "-map_metadata -1 -map_chapters -1 -threads 4 -t 3600"
        );
    }

    #[test]
    fn a_product_plays_no_longer_than_allowed() {
        let duration = |answer| read_duration(answer, source(LIMITS));
        assert_eq!(duration("12.5\n"), Some(12.5));
        assert_eq!(duration("3600.04\n"), Some(3600.04));
        for answer in ["", "N/A\n", "3700\n", "1e308\n", "-1\n", "inf\n", "nan\n"] {
            assert_eq!(duration(answer), None, "{answer}");
        }
    }

    #[test]
    fn larger_and_faster_videos_may_have_more_bits() {
        let megabits = |size, frame_rate| {
            let bits = max_bit_rate(size, &video(4, 4, frame_rate));
            (bits / 1e5).round() / 10.0
        };
        assert_eq!(megabits((640, 360), 30.0), 1.6);
        assert_eq!(megabits((1920, 1080), 5.0), 8.2);
        assert_eq!(megabits((1920, 1080), 30.0), 8.2);
        assert_eq!(megabits((1920, 1080), 60.0), 11.6);
        assert_eq!(megabits((3840, 2160), 60.0), 32.8);

        let mut uneven = video(4, 4, 5.0);
        uneven.motion.as_mut().unwrap().output_frame_rate = Some(60.0);
        let fast = max_bit_rate((1920, 1080), &video(4, 4, 60.0));
        assert_eq!(max_bit_rate((1920, 1080), &uneven), fast);
    }
}
