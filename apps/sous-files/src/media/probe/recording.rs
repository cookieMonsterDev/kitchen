//! Videos and audio files. Their headers say everything, except in some files from browsers.

use std::ffi::OsString;

use super::{
    Contents, Motion, Picture, Sound,
    answer::{self, Answer, Stream, ratio},
    ask, damaged, input_arguments, invalid, is_too_fast,
};
use crate::media::{
    InputFormat, InputKind, MediaError, Source,
    process::{self, Tool, last_reported, split},
};

const ENTRIES: &str = "stream=index,codec_type,codec_name,width,height,sample_aspect_ratio,pix_fmt,\
    color_space,color_primaries,color_transfer,r_frame_rate,avg_frame_rate:\
    stream_disposition=default,attached_pic:\
    stream_side_data=side_data_type,displaymatrix,crop_top,crop_bottom,crop_left,crop_right:\
    format=start_time,duration";

/// The most pixels that ffprobe has a number for. With less, it cannot tell the size of a larger
/// picture.
const ANY_SIZE: &str = "2147483647";

/// A higher `r_frame_rate` only says that the times are irregular.
const MAX_GUESSED_FRAME_RATE: f64 = 210.0;

/// Keeps the motion of nearly every recording, and most screens show no more.
const HIGH_FRAME_RATE: f64 = 60.0;

/// Enough to recognize an uneven recording, and few enough for what is read of the output of
/// ffprobe.
const MAX_LISTED_FRAMES: usize = 50_000;

/// The tracks that jobs use.
struct Tracks<'a> {
    video: Option<&'a Stream>,
    audio: Option<&'a Stream>,
}

#[derive(Debug, PartialEq)]
struct Timing {
    seconds: f64,
    /// Zero without a video.
    frame_rate: f64,
}

pub async fn examine(source: Source<'_>) -> Result<Contents, MediaError> {
    // ffprobe opens a decoder for every track, and gives up when it may not. One track that no
    // job uses, such as cover art, must not be the reason to refuse a file.
    let decoders = InputFormat::all_decoders();
    let options = ["-codec_whitelist", &decoders, "-max_pixels", ANY_SIZE];
    let answer = ask(source, ENTRIES, &options).await?;
    let tracks = Tracks::choose(&answer, source.format);
    tracks.check_codecs(source)?;
    let seconds = declared_seconds(&answer, source.format);
    let timing = match declared_timing(seconds, &tracks, source) {
        Some(timing) => timing,
        None => measure(source, &tracks, seconds).await?,
    };
    let mut contents = contents(&answer, &tracks, &timing).ok_or_else(|| invalid(source.format))?;
    if let (Some(video), Some(picture)) = (tracks.video, &mut contents.picture)
        && let Some(motion) = &mut picture.motion
        && let Some(limits) = source.limits.playback
    {
        let rate = output_frame_rate(source, video, motion.frame_rate, &options).await?;
        motion.output_frame_rate = rate.map(|rate| rate.min(limits.max_frame_rate.into()));
    }
    Ok(contents)
}

impl<'a> Tracks<'a> {
    fn choose(answer: &'a Answer, format: InputFormat) -> Self {
        let choose = |kind| {
            answer
                .streams
                .iter()
                .filter(|track| track.codec_type == kind && track.disposition.attached_pic == 0)
                // The first of the best ones.
                .min_by_key(|track| {
                    let is_decoded = format.decodes(&track.codec_name);
                    (!is_decoded, track.disposition.default == 0)
                })
        };
        Self {
            video: choose("video").filter(|_| format.kind() == InputKind::Video),
            audio: choose("audio"),
        }
    }

    fn check_codecs(&self, source: Source<'_>) -> Result<(), MediaError> {
        let format = source.format;
        // A picture of a video does not need the sound.
        let audio = self.audio.filter(|_| source.limits.playback.is_some());
        for (kind, track) in [("video", self.video), ("audio", audio)] {
            let Some(track) = track else { continue };
            if !format.decodes(&track.codec_name) {
                let codec = match track.codec_name.as_str() {
                    "" => "unknown",
                    codec => codec,
                };
                return Err(MediaError::InvalidFile(format!(
                    "the {kind} codec is {codec}, which is not supported in {} files",
                    format.name()
                )));
            }
        }
        Ok(())
    }
}

fn declared_seconds(answer: &Answer, format: InputFormat) -> Option<f64> {
    if format == InputFormat::Mp3 {
        // Many have no duration, and ffprobe then guesses one from the first frames.
        return None;
    }
    let number = |text: &Option<String>| text.as_deref()?.parse::<f64>().ok();
    let mut seconds = number(&answer.format.duration)?;
    if matches!(format, InputFormat::Webm | InputFormat::Mkv) {
        // They declare when the recording ends, and it need not start at zero.
        seconds -= number(&answer.format.start_time).map_or(0.0, |start| start.max(0.0));
    }
    (seconds > 0.0).then_some(seconds)
}

/// Returns `None` when only the whole file can tell.
fn declared_timing(seconds: Option<f64>, tracks: &Tracks, source: Source<'_>) -> Option<Timing> {
    let seconds = seconds?;
    let frame_rate = match tracks.video {
        Some(video) => ratio(&video.avg_frame_rate)?,
        None => 0.0,
    };
    // Without a declared rate, ffprobe guesses it from the first frames. For a recording of a
    // browser that can be 1000, which must not be the reason to refuse a file.
    let limits = source.limits.playback;
    let is_doubtful = limits.is_some_and(|limits| is_too_fast(frame_rate, limits));
    (!is_doubtful).then_some(Timing {
        seconds,
        frame_rate,
    })
}

/// Reads the whole file, but decodes nothing.
async fn measure(
    source: Source<'_>,
    tracks: &Tracks<'_>,
    declared_seconds: Option<f64>,
) -> Result<Timing, MediaError> {
    let mut arguments: Vec<OsString> = vec!["-nostdin".into()];
    arguments.extend(input_arguments(source, 1));
    for track in [tracks.video, tracks.audio].into_iter().flatten() {
        arguments.extend(["-map".into(), format!("0:{}", track.index).into()]);
    }
    arguments.extend(split("-c copy -progress - -stats_period 3600 -f null -"));
    let progress = process::run(Tool::Ffmpeg, &arguments, source)
        .await
        .map_err(|error| damaged(error, source.format))?;
    read_progress(&String::from_utf8_lossy(&progress), declared_seconds)
        .ok_or_else(|| invalid(source.format))
}

/// Reads the last of the reports of ffmpeg. Returns `None` when the file plays nothing.
fn read_progress(reports: &str, declared_seconds: Option<f64>) -> Option<Timing> {
    let seconds = match declared_seconds {
        Some(seconds) => seconds,
        None => last_reported(reports, "out_time_us")? / 1_000_000.0,
    };
    let frames = last_reported(reports, "frame").unwrap_or_default();
    (seconds > 0.0).then_some(Timing {
        seconds,
        frame_rate: frames / seconds,
    })
}

/// Chooses the frame rate for videos made of this one. Returns `None` when `r_frame_rate` is
/// right, which ffmpeg uses by itself.
async fn output_frame_rate(
    source: Source<'_>,
    video: &Stream,
    average: f64,
    options: &[&str],
) -> Result<Option<f64>, MediaError> {
    let Some(guess) = ratio(&video.r_frame_rate) else {
        return Ok(None);
    };
    let high = average.max(HIGH_FRAME_RATE);
    // The guess comes from the first seconds, and some videos start slower than they go on.
    if guess < average * 0.95 {
        return Ok(Some(high));
    }
    if guess <= MAX_GUESSED_FRAME_RATE {
        return Ok(None);
    }
    let mut times = frame_times(source, video, options).await?;
    let is_uneven = is_uneven(&mut times, average);
    Ok(Some(if is_uneven { high } else { average }))
}

/// Reads when the frames are shown, in seconds and in the order of the file, but decodes nothing.
async fn frame_times(
    source: Source<'_>,
    video: &Stream,
    options: &[&str],
) -> Result<Vec<f64>, MediaError> {
    let mut arguments = input_arguments(source, 1);
    arguments.extend(options.iter().map(OsString::from));
    arguments.extend(split(&format!(
        "-select_streams {} -read_intervals %+#{MAX_LISTED_FRAMES} \
        -show_entries packet=pts_time -of default=nk=1:nw=1",
        video.index
    )));
    let answer = process::run(Tool::Ffprobe, &arguments, source)
        .await
        .map_err(|error| damaged(error, source.format))?;
    Ok(read_times(&String::from_utf8_lossy(&answer)))
}

fn read_times(answer: &str) -> Vec<f64> {
    let times = answer.lines().filter_map(|line| line.parse::<f64>().ok());
    times.filter(|time| time.is_finite()).collect()
}

/// Tells whether any second has many more frames than the average one, as in the recording of a
/// screen on which little happens.
fn is_uneven(times: &mut [f64], average: f64) -> bool {
    // A camera that drops some frames is not uneven.
    const TOLERANCE: f64 = 1.3;
    times.sort_by(f64::total_cmp);
    let many = ((average * TOLERANCE) as usize).saturating_add(1);
    let mut groups = times.windows(many);
    groups.any(|frames| frames[many - 1] - frames[0] < 1.0)
}

/// Returns `None` when there is nothing to see or hear.
fn contents(answer: &Answer, tracks: &Tracks, timing: &Timing) -> Option<Contents> {
    let picture = match tracks.video {
        Some(video) => Some(picture(answer, video, timing.frame_rate)?),
        None => None,
    };
    let sound = tracks.audio.map(|audio| Sound {
        track: audio.index,
        codec: audio.codec_name.clone(),
    });
    (picture.is_some() || sound.is_some()).then_some(Contents {
        picture,
        sound,
        duration: Some(timing.seconds),
    })
}

fn picture(answer: &Answer, video: &Stream, frame_rate: f64) -> Option<Picture> {
    let layer = answer.stream(video.index)?;
    let mut picture = answer::picture(&layer, None);
    if video.image.has_hd_matrix() {
        picture.filters += ",setparams=colorspace=bt709";
    }
    picture.has_alpha = video.image.has_alpha();
    picture.motion = Some(Motion {
        codec: video.codec_name.clone(),
        frame_rate,
        output_frame_rate: None,
    });
    Some(picture)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        media::{
            Limits, PlaybackLimits,
            probe::Colors,
            testing::{self, LIMITS},
        },
        model::Media,
    };

    /// The start of what ffprobe says about a video of an iPhone, which has a rotation, HDR and
    /// a time code.
    const IPHONE: &str = r#"{ "streams": [
        { "index": 0, "codec_name": "hevc", "codec_type": "video", "width": 1920, "height": 1080,
        "sample_aspect_ratio": "1:1", "pix_fmt": "yuv420p10le", "color_space": "bt2020nc",
        "color_transfer": "arib-std-b67", "color_primaries": "bt2020",
        "avg_frame_rate": "30000/1001", "disposition": { "default": 1, "attached_pic": 0 },
        "side_data_list": [ { "side_data_type": "Display Matrix", "displaymatrix":
        "\n00000000: 0 65536 0\n00000001: -65536 0 0\n00000002: 0 0 1073741824\n" } ] },
        { "index": 1, "codec_name": "aac", "codec_type": "audio", "channels": 2,
        "avg_frame_rate": "0/0", "disposition": { "default": 1, "attached_pic": 0 } },
        { "index": 2, "codec_type": "data", "avg_frame_rate": "30000/1001",
        "disposition": { "default": 0, "attached_pic": 0 } } ],
        "format": { "duration": "12.500000" } }"#;

    fn source(format: InputFormat, playback: Option<PlaybackLimits>) -> Source<'static> {
        Source {
            format,
            ..testing::source(Limits { playback, ..LIMITS })
        }
    }

    const PLAYBACK: Option<PlaybackLimits> = LIMITS.playback;

    /// What the headers in an answer of ffprobe say, if they say everything.
    fn declared(json: &str, source: Source<'_>) -> Result<Option<Contents>, MediaError> {
        let answer = serde_json::from_str(json).unwrap();
        let tracks = Tracks::choose(&answer, source.format);
        tracks.check_codecs(source)?;
        let seconds = declared_seconds(&answer, source.format);
        let timing = declared_timing(seconds, &tracks, source);
        Ok(timing.and_then(|timing| contents(&answer, &tracks, &timing)))
    }

    fn video(width: u32, json: &str) -> Picture {
        let json = format!(
            r#"{{ "streams": [ {{ "codec_type": "video", "codec_name": "h264",
            "avg_frame_rate": "25/1", "width": {width}, "height": 480, {json} }} ],
            "format": {{ "duration": "1.0" }} }}"#
        );
        let contents = declared(&json, source(InputFormat::Mov, PLAYBACK));
        contents.unwrap().unwrap().picture.unwrap()
    }

    #[test]
    fn reads_a_video_of_a_phone() {
        let contents = declared(IPHONE, source(InputFormat::Mov, PLAYBACK));
        let contents = contents.unwrap().unwrap();
        assert_eq!(
            contents.media(),
            Media {
                width: Some(1080),
                height: Some(1920),
                duration_seconds: Some(12.5),
                video_codec: Some("hevc".to_owned()),
                audio_codec: Some("aac".to_owned()),
            }
        );
        let sound = contents.sound.unwrap();
        assert_eq!(sound.track, 1);
        let picture = contents.picture.unwrap();
        assert_eq!(picture.filters, "[0:0]null,transpose=clock");
        assert_eq!(picture.colors, Colors::CodePoints);
        assert!(!picture.has_alpha);
        assert!((picture.motion.unwrap().frame_rate - 29.97).abs() < 0.001);
    }

    #[test]
    fn an_audio_file_has_no_picture() {
        let contents = declared(IPHONE, source(InputFormat::M4a, PLAYBACK));
        let contents = contents.unwrap().unwrap();
        assert_eq!(contents.picture, None);
        assert_eq!(contents.sound.unwrap().codec, "aac");
    }

    #[test]
    fn chooses_the_default_track_that_it_can_decode() {
        let chosen = |tracks: &[(&str, u8, u8)]| {
            let tracks: Vec<_> = tracks
                .iter()
                .enumerate()
                .map(|(index, (codec, default, attached_pic))| {
                    format!(
                        r#"{{ "index": {index}, "codec_type": "video", "codec_name": "{codec}",
                        "disposition": {{ "default": {default}, "attached_pic": {attached_pic} }} }}"#
                    )
                })
                .collect();
            let json = format!(r#"{{ "streams": [ {} ] }}"#, tracks.join(","));
            let answer = serde_json::from_str(&json).unwrap();
            let tracks = Tracks::choose(&answer, InputFormat::Mkv);
            tracks.video.map(|track| track.index)
        };
        assert_eq!(chosen(&[("h264", 0, 0), ("h264", 0, 0)]), Some(0));
        assert_eq!(chosen(&[("h264", 0, 0), ("vp9", 1, 0)]), Some(1));
        assert_eq!(chosen(&[("mpeg2video", 1, 0), ("h264", 0, 0)]), Some(1));
        assert_eq!(chosen(&[("mpeg2video", 0, 0), ("vc1", 1, 0)]), Some(1));
        assert_eq!(chosen(&[("mjpeg", 1, 1), ("h264", 0, 0)]), Some(1));
        assert_eq!(chosen(&[("mjpeg", 1, 1)]), None);
    }

    #[test]
    fn names_a_codec_that_it_cannot_decode() {
        let json = |video, audio| {
            format!(
                r#"{{ "streams": [
                {{ "codec_type": "video", "codec_name": "{video}", "avg_frame_rate": "25/1" }},
                {{ "codec_type": "audio", "codec_name": "{audio}" }} ],
                "format": {{ "duration": "1.0" }} }}"#
            )
        };
        let error = |video, audio, playback| {
            let result = declared(&json(video, audio), source(InputFormat::Mkv, playback));
            match result {
                Ok(_) => None,
                Err(MediaError::InvalidFile(message)) => Some(message),
                Err(error) => panic!("{error:?}"),
            }
        };
        assert_eq!(
            error("mpeg2video", "aac", None).unwrap(),
            "the video codec is mpeg2video, which is not supported in MKV files"
        );
        assert_eq!(
            error("h264", "dts", PLAYBACK).unwrap(),
            "the audio codec is dts, which is not supported in MKV files"
        );
        let long = "x".repeat(33);
        for name in ["", "http://evil.example", &long] {
            assert_eq!(
                error(name, "", None).unwrap(),
                "the video codec is unknown, which is not supported in MKV files"
            );
        }
        assert_eq!(error("h264", "dts", None), None);

        let contents = declared(&json("h264", "a b"), source(InputFormat::Mkv, None));
        assert_eq!(contents.unwrap().unwrap().media().audio_codec, None);
    }

    #[test]
    fn measures_what_the_headers_do_not_say() {
        let is_declared = |format, frame_rate: &str, duration: &str, playback| {
            let json = format!(
                r#"{{ "streams": [
                {{ "index": 0, "codec_type": "audio", "codec_name": "mp3" }},
                {{ "index": 1, "codec_type": "video", "codec_name": "h264",
                "avg_frame_rate": "{frame_rate}" }} ], "format": {{ {duration} }} }}"#
            );
            let contents = declared(&json, source(format, playback));
            contents.unwrap().is_some()
        };
        let second = r#""duration": "1.000000""#;
        assert!(is_declared(InputFormat::Mkv, "25/1", second, PLAYBACK));
        assert!(!is_declared(InputFormat::Mkv, "25/1", "", PLAYBACK));
        let zero = r#""duration": "0.000000""#;
        assert!(!is_declared(InputFormat::Mkv, "25/1", zero, PLAYBACK));
        assert!(!is_declared(InputFormat::Mkv, "0/0", second, None));
        assert!(!is_declared(InputFormat::Mkv, "1000/1", second, PLAYBACK));
        assert!(is_declared(InputFormat::Mkv, "1000/1", second, None));
        assert!(!is_declared(InputFormat::Mp3, "", second, PLAYBACK));
    }

    #[test]
    fn a_recording_plays_from_its_first_moment() {
        let seconds = |format, start: &str| {
            let json = format!(
                r#"{{ "format": {{ "duration": "12.500000", "start_time": "{start}" }} }}"#
            );
            declared_seconds(&serde_json::from_str(&json).unwrap(), format)
        };
        assert_eq!(seconds(InputFormat::Mkv, "10.000000"), Some(2.5));
        assert_eq!(seconds(InputFormat::Webm, "10.000000"), Some(2.5));
        assert_eq!(seconds(InputFormat::Mkv, "-0.007000"), Some(12.5));
        assert_eq!(seconds(InputFormat::Mkv, "12.500000"), None);
        assert_eq!(seconds(InputFormat::Mov, "10.000000"), Some(12.5));
    }

    #[test]
    fn reads_the_last_report_of_ffmpeg() {
        let reports = "frame=10\nout_time_us=400000\nprogress=continue\n\
            frame=50\nout_time_us=2000000\nout_time=00:00:02.000000\nprogress=end\n";
        let timing = |seconds, frame_rate| {
            Some(Timing {
                seconds,
                frame_rate,
            })
        };
        assert_eq!(read_progress(reports, None), timing(2.0, 25.0));
        assert_eq!(read_progress(reports, Some(2.5)), timing(2.5, 20.0));
        let sound = "out_time_us=500000\nprogress=end\n";
        assert_eq!(read_progress(sound, None), timing(0.5, 0.0));
        assert_eq!(read_progress("frame=0\nout_time_us=N/A\n", None), None);
        for number in ["inf", "nan"] {
            let reports = format!("out_time_us={number}\n");
            assert_eq!(read_progress(&reports, None), None);
        }
        assert_eq!(read_progress("", None), None);
    }

    #[test]
    fn reads_the_times_of_frames() {
        let answer = "0.000000\n0.040000\nN/A\n-0.020000\ninf\n\n12.5\n";
        assert_eq!(read_times(answer), [0.0, 0.04, -0.02, 12.5]);
    }

    #[test]
    fn a_recording_that_is_mostly_still_is_uneven() {
        let frames =
            |start: f64, count: u32| (0..count).map(move |index| start + f64::from(index) / 30.0);
        let is_uneven = |times: Vec<f64>, seconds: f64| {
            // In the order of a file with frames that refer to later ones.
            let mut times: Vec<_> = times.into_iter().rev().collect();
            let average = times.len() as f64 / seconds;
            is_uneven(&mut times, average)
        };
        assert!(!is_uneven(frames(0.0, 300).collect(), 10.0));
        let with_drops = frames(0.0, 300)
            .enumerate()
            .filter(|(index, _)| index % 7 != 0);
        assert!(!is_uneven(with_drops.map(|(_, time)| time).collect(), 10.0));
        let slides = (0..10).map(|index| f64::from(index) * 60.0);
        assert!(is_uneven(slides.collect(), 600.0));
        let menus = frames(1.0, 10).chain(frames(9.0, 10)).chain([20.0]);
        assert!(is_uneven(menus.collect(), 20.0));
        assert!(!is_uneven(Vec::new(), 0.0));
    }

    #[test]
    fn makes_the_pixels_square() {
        let picture = |shape: &str| {
            let picture = video(720, &format!(r#""sample_aspect_ratio": "{shape}""#));
            (picture.filters, picture.width, picture.height)
        };
        let original = ("[0:0]null".to_owned(), 720, 480);
        for shape in ["1:1", "0:1", "N/A", "10000:10001"] {
            assert_eq!(picture(shape), original, "{shape}");
        }
        let wide = "[0:0]null,scale=960:480,setsar=1".to_owned();
        assert_eq!(picture("4:3"), (wide, 960, 480));
        let narrow = "[0:0]null,scale=720:540,setsar=1".to_owned();
        assert_eq!(picture("8:9"), (narrow, 720, 540));
        assert_eq!(picture("1:1000000000").2, u32::MAX);
    }

    #[test]
    fn crops_stretches_and_then_turns() {
        let picture = video(
            720,
            r#""sample_aspect_ratio": "2:1", "side_data_list": [
            { "side_data_type": "Frame Cropping", "crop_top": 0, "crop_bottom": 80,
            "crop_left": 20, "crop_right": 100 },
            { "side_data_type": "Display Matrix", "displaymatrix":
            "\n00000000: 0 -65536 0\n00000001: 65536 0 0\n00000002: 0 0 1073741824\n" } ]"#,
        );
        assert_eq!(
            picture.filters,
            "[0:0]crop=600:400:20:0:exact=1,scale=1200:400,setsar=1,transpose=cclock"
        );
        assert_eq!((picture.width, picture.height), (400, 1200));
    }

    #[test]
    fn recognizes_the_colors_of_a_video() {
        let picture = |width, json: &str| {
            let picture = video(width, json);
            let has_hd_matrix = picture.filters.ends_with(",setparams=colorspace=bt709");
            (picture.colors, picture.has_alpha, has_hd_matrix)
        };
        for (width, json, expected) in [
            (720, r#""pix_fmt": "yuv420p""#, (Colors::Srgb, false, false)),
            (1280, r#""pix_fmt": "yuv420p""#, (Colors::Srgb, false, true)),
            (
                1280,
                r#""pix_fmt": "yuv420p", "color_space": "smpte170m",
                "color_primaries": "smpte170m", "color_transfer": "smpte170m""#,
                (Colors::Srgb, false, false),
            ),
            (
                720,
                r#""pix_fmt": "yuv420p", "color_space": "bt709""#,
                (Colors::Srgb, false, true),
            ),
            (1280, r#""pix_fmt": "gbrp""#, (Colors::Srgb, false, false)),
            (
                720,
                r#""pix_fmt": "yuva444p12le""#,
                (Colors::Srgb, true, false),
            ),
            (
                720,
                r#""color_primaries": "bt2020", "color_transfer": "smpte2084""#,
                (Colors::CodePoints, false, false),
            ),
        ] {
            assert_eq!(picture(width, json), expected, "{json}");
        }
    }
}
