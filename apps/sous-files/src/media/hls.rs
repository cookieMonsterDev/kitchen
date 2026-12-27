//! Playlists and segments for streaming in several resolutions.

use std::{
    ffi::OsString,
    fmt::Display,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::FileExt,
    path::Path,
};

use rustix::fs::statvfs;
use tokio::task::spawn_blocking;

use super::{
    Contents, MediaError, OUTPUT, Product, Source, Stage, encoding, open_made_file,
    probe::{Picture, Sound},
    process::{last_reported, split},
};
use crate::model::Media;

const MASTER_PLAYLIST: &str = "master.m3u8";
const PLAYLIST_TYPE: &str = "application/vnd.apple.mpegurl";

const SEGMENT_SECONDS: u32 = 6;

/// ffmpeg cuts the sound up to two frames too early. With a frame every few seconds, as in some
/// recordings of slides, that is a whole segment.
const MIN_FRAME_RATE: u32 = 10;

/// Far more than the playlist of a day or the start of a stream has.
const MAX_TEXT_BYTES: u64 = 1 << 20;

/// More than the encoder ever gives to stereo.
const MAX_SOUND_BIT_RATE: u64 = 500_000;

/// With less space, a disk counts as full.
const MIN_FREE_BYTES: u64 = 64 << 20;

/// One resolution of the stream.
#[derive(Clone, Debug, PartialEq)]
struct Variant {
    /// As the recipe says it. The names of its files start with it.
    resolution: u32,
    width: u32,
    height: u32,
    max_bit_rate: u64,
}

/// What ffmpeg made for a variant.
#[derive(Debug, PartialEq)]
struct MadeVariant {
    /// How a playlist names the video codec with its profile and level.
    video_codec: String,
    segments: Vec<Segment>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Segment {
    seconds: f64,
    bytes: u64,
}

pub async fn convert(
    source: Source<'_>,
    contents: &Contents,
    resolutions: &[u32],
) -> Result<Vec<Stage>, MediaError> {
    let picture = contents.picture()?;
    let duration = contents.duration.expect("only a still image has none");
    let variants = variants(picture, resolutions);
    // Opens the file again for its sound. With only one input, ffmpeg keeps all that it makes of
    // the picture in memory while it looks for the rest of a sound that has ended.
    let mut options = match contents.sound {
        Some(_) => encoding::input_options(source, Some(picture)),
        None => Vec::new(),
    };
    let sound = contents.sound.as_ref();
    options.extend(output_options(source, picture, sound, duration, &variants));
    let report = encoding::run(source, Some(picture), options).await?;

    let directory = source.directory.join(OUTPUT);
    let has_sound = sound.is_some();
    let max_frame_rate = max_frame_rate(source);
    let finish = move || {
        finish(
            &directory,
            &variants,
            has_sound,
            duration,
            max_frame_rate,
            &report,
        )
        .map_err(|error| explain(error, is_full(&directory)))
    };
    spawn_blocking(finish).await.map_err(io::Error::other)?
}

/// ffmpeg goes on and succeeds when it cannot write a segment or a playlist, so a full disk only
/// shows in what is missing.
fn explain(error: MediaError, is_disk_full: bool) -> MediaError {
    match error {
        MediaError::Failed(problem) if is_disk_full => {
            let problem = format!("the temporary disk is full: {problem}");
            io::Error::new(io::ErrorKind::StorageFull, problem).into()
        }
        error => error,
    }
}

fn is_full(directory: &Path) -> bool {
    statvfs(directory).is_ok_and(|disk| disk.f_bavail * disk.f_frsize < MIN_FREE_BYTES)
}

/// Every resolution below that of the picture, and the smallest of the others in the size of the
/// picture, in the order of the recipe.
fn variants(picture: &Picture, resolutions: &[u32]) -> Vec<Variant> {
    let shorter = picture.width.min(picture.height);
    let largest = resolutions
        .iter()
        .copied()
        .filter(|&resolution| resolution >= shorter)
        .min();
    resolutions
        .iter()
        .copied()
        .filter(|&resolution| resolution < shorter || Some(resolution) == largest)
        .map(|resolution| {
            // Never above the size of the picture.
            let limit = u64::from(resolution.min(shorter));
            let shrink = |side: u32| {
                let shorter = u64::from(shorter);
                let rounded = (u64::from(side) * limit + shorter / 2) / shorter;
                u32::try_from(rounded).unwrap_or(side)
            };
            let (width, height) =
                encoding::even_size(shrink(picture.width), shrink(picture.height));
            Variant {
                resolution,
                width,
                height,
                max_bit_rate: encoding::max_bit_rate((width, height), picture) as u64,
            }
        })
        .collect()
}

fn output_options(
    source: Source<'_>,
    picture: &Picture,
    sound: Option<&Sound>,
    duration: f64,
    variants: &[Variant],
) -> Vec<OsString> {
    let sizes: Vec<_> = variants.iter().map(Variant::size).collect();
    let mut options = encoding::picture_options(picture, &sizes, &endless(source, picture));
    if let Some(sound) = sound {
        let graph = sound_graph(sound, variants.len());
        options.extend(["-filter_complex".into(), graph.into()]);
    }
    let mut streams = Vec::new();
    for (index, variant) in variants.iter().enumerate() {
        let max_bit_rate = variant.max_bit_rate;
        options.extend(split(&format!(
            "-map [video{index}] -maxrate:v:{index} {max_bit_rate} -bufsize:v:{index} {}",
            2 * max_bit_rate
        )));
        let mut stream = format!("v:{index},name:{}", variant.resolution);
        if sound.is_some() {
            options.extend(split(&format!("-map [sound{index}]")));
            stream += &format!(",a:{index}");
        }
        streams.push(stream);
    }
    options.extend(encoding::output_options(source));
    // Ends the picture and the sound, and replaces the limit, which is never shorter.
    options.extend(split(&format!("-t {duration}")));
    options.extend(split(encoding::H264));
    options.extend(split(encoding::AAC));
    // No key frames where the scene changes, so that they are the same in every resolution.
    // Without the delta of zero, ffmpeg waits only ten seconds for the picture, and then puts
    // the sound into the wrong segment.
    options.extend(split(&format!(
        "-sc_threshold 0 -force_key_frames expr:gte(t,n_forced*{SEGMENT_SECONDS}) \
        -max_interleave_delta 0 \
        -f hls -hls_time {SEGMENT_SECONDS} -hls_playlist_type vod -hls_segment_type fmp4 \
        -hls_flags independent_segments"
    )));
    // ffmpeg does not fill in this name when there is only one variant.
    let initial = match variants {
        [variant] => variant.initial_name(),
        _ => "%v_init.mp4".to_owned(),
    };
    options.extend(["-hls_fmp4_init_filename".into(), initial.into()]);
    options.extend([
        "-hls_segment_filename".into(),
        format!("{OUTPUT}/%v_%05d.m4s").into(),
    ]);
    options.extend(["-var_stream_map".into(), streams.join(" ").into()]);
    options.push(format!("{OUTPUT}/%v.m3u8").into());
    options
}

fn max_frame_rate(source: Source<'_>) -> u32 {
    source.limits.playback.map_or(MIN_FRAME_RATE, |playback| {
        playback.max_frame_rate.max(MIN_FRAME_RATE)
    })
}

/// Gives the picture a constant frame rate from the start of the stream, and then repeats its
/// last frame. Every segment needs a picture and sound, or its times in the playlist are wrong
/// and a player stops, but one of them can end earlier or start later.
fn endless(source: Source<'_>, picture: &Picture) -> String {
    let max_frame_rate = max_frame_rate(source);
    let frame_rate = match picture.output_frame_rate() {
        Some(frame_rate) => frame_rate.to_string(),
        None => "source_fps".to_owned(),
    };
    format!(
        ",fps=fps=clip({frame_rate}\\,{MIN_FRAME_RATE}\\,{max_frame_rate}):start_time=0\
        ,tpad=stop=-1:stop_mode=clone"
    )
}

/// Turns the sound of the second input into the streams `sound0`, `sound1` and so on, one for
/// each variant, and lets silence follow it.
///
/// They must come from one graph. If a decoder feeds several, ffmpeg 9.1 can wait forever: it
/// wakes only the first of them.
fn sound_graph(sound: &Sound, count: usize) -> String {
    let copies: String = (0..count).map(|index| format!("[sound{index}]")).collect();
    format!(
        "[1:{}]{}{},apad,asplit={count}{copies}",
        sound.track,
        encoding::FILL_PAUSES,
        encoding::COMMON_SOUND
    )
}

/// Writes the playlists, and lists all files. In a master playlist, ffmpeg would leave out the
/// frame rate, and every variant of a video that is shorter than half a second. The others are
/// written again, because a hijacked ffmpeg could name any address in them.
fn finish(
    directory: &Path,
    variants: &[Variant],
    has_sound: bool,
    duration: f64,
    max_frame_rate: u32,
    report: &str,
) -> Result<Vec<Stage>, MediaError> {
    // Those of the first variant.
    let frames = last_reported(report, "frame")
        .ok_or_else(|| incomplete("the report", "it does not count the frames"))?;
    let mut master = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n".to_owned();
    let mut files = Vec::new();
    let mut playlists = Vec::new();
    for variant in variants {
        let made = MadeVariant::read(directory, variant, duration)?;
        let duration = made.duration();
        write_playlist(directory, &variant.playlist_name(), &made.playlist(variant))?;
        let sound_codec = if has_sound { ",mp4a.40.2" } else { "" };
        master += &format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={},AVERAGE-BANDWIDTH={},RESOLUTION={}x{},\
            FRAME-RATE={:.3},CODECS=\"{}{sound_codec}\"\n{}\n",
            made.peak_bit_rate().ceil(),
            made.average_bit_rate().ceil(),
            variant.width,
            variant.height,
            // A hijacked ffmpeg could report any number.
            (frames / duration).min(max_frame_rate.into()),
            made.video_codec,
            variant.playlist_name(),
        );
        files.push(unlisted(variant.initial_name(), "video/mp4"));
        files.extend(
            (0..made.segments.len())
                .map(|index| unlisted(variant.segment_name(index), "video/iso.segment")),
        );
        playlists.push(Product {
            name: variant.playlist_name(),
            content_type: PLAYLIST_TYPE,
            media: Some(Media {
                width: Some(variant.width),
                height: Some(variant.height),
                duration_seconds: Some(duration),
                ..Media::default()
            }),
        });
    }

    write_playlist(directory, MASTER_PLAYLIST, &master)?;
    let largest = playlists
        .iter()
        .filter_map(|playlist| playlist.media.clone())
        .max_by_key(|media| media.width);
    let master = Product {
        name: MASTER_PLAYLIST.to_owned(),
        content_type: PLAYLIST_TYPE,
        media: largest,
    };
    Ok(vec![files, playlists, vec![master]])
}

/// Replaces a file with this name, but does not follow a link that a hijacked ffmpeg may have
/// left.
fn write_playlist(directory: &Path, name: &str, playlist: &str) -> io::Result<()> {
    let path = directory.join(name);
    match fs::remove_file(&path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    File::create_new(path)?.write_all(playlist.as_bytes())
}

/// A file that only its playlist names.
fn unlisted(name: String, content_type: &'static str) -> Product {
    Product {
        name,
        content_type,
        media: None,
    }
}

impl Variant {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn playlist_name(&self) -> String {
        format!("{}.m3u8", self.resolution)
    }

    fn initial_name(&self) -> String {
        format!("{}_init.mp4", self.resolution)
    }

    fn segment_name(&self, index: usize) -> String {
        format!("{}_{index:05}.m4s", self.resolution)
    }

    /// About twice what ffmpeg can make of a video of this duration. The buffer of the encoder
    /// lets it exceed the bit rate for two seconds.
    fn max_bytes(&self, duration: f64) -> u64 {
        let bytes_per_second = (self.max_bit_rate + MAX_SOUND_BIT_RATE) / 8;
        (2.0 * (duration + 2.0) * bytes_per_second as f64) as u64
    }
}

fn incomplete(name: &str, problem: impl Display) -> MediaError {
    MediaError::Failed(format!("{name} is incomplete: {problem}"))
}

impl MadeVariant {
    /// Refuses more segments, seconds and bytes than ffmpeg makes of a video of this duration.
    /// A hijacked one could leave files that take days to read, and fill the bucket.
    fn read(directory: &Path, variant: &Variant, duration: f64) -> Result<Self, MediaError> {
        let open = |name: &str| {
            let file = open_made_file(&directory.join(name));
            file.map_err(|error| incomplete(name, error))
        };
        let read = |name: &str| {
            let mut content = Vec::new();
            let result = open(name)?
                .take(MAX_TEXT_BYTES + 1)
                .read_to_end(&mut content);
            result.map_err(|error| incomplete(name, error))?;
            if content.len() as u64 > MAX_TEXT_BYTES {
                return Err(MediaError::Failed(format!("{name} is too large")));
            }
            Ok(content)
        };

        let playlist_name = variant.playlist_name();
        let playlist = String::from_utf8(read(&playlist_name)?)
            .map_err(|error| incomplete(&playlist_name, error))?;
        if !playlist.ends_with("#EXT-X-ENDLIST\n") {
            return Err(incomplete(&playlist_name, "it has no end"));
        }
        let max_segments = (duration / f64::from(SEGMENT_SECONDS)) as usize + 2;
        let mut segments = Vec::new();
        for (index, seconds) in durations(&playlist).enumerate() {
            if index == max_segments {
                let problem = format!("{playlist_name} names too many segments");
                return Err(MediaError::Failed(problem));
            }
            let name = variant.segment_name(index);
            segments.push(Segment {
                seconds: seconds
                    .ok_or_else(|| incomplete(&playlist_name, "a segment has no duration"))?,
                bytes: segment_size(&open(&name)?)
                    .ok_or_else(|| incomplete(&name, "it does not end with its frames"))?,
            });
        }
        if segments.is_empty() {
            return Err(incomplete(&playlist_name, "it names no segment"));
        }
        let seconds: f64 = segments.iter().map(|segment| segment.seconds).sum();
        if seconds > duration + f64::from(SEGMENT_SECONDS) {
            let problem = format!("{playlist_name} plays longer than the video");
            return Err(MediaError::Failed(problem));
        }
        let bytes: u64 = segments.iter().map(|segment| segment.bytes).sum();
        if bytes > variant.max_bytes(duration) {
            let problem = format!("the segments of {playlist_name} are too large");
            return Err(MediaError::Failed(problem));
        }
        let initial_name = variant.initial_name();
        Ok(Self {
            video_codec: video_codec(&read(&initial_name)?)
                .ok_or_else(|| incomplete(&initial_name, "it does not name the codec"))?,
            segments,
        })
    }

    fn playlist(&self, variant: &Variant) -> String {
        let mut playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{:.0}\n#EXT-X-MEDIA-SEQUENCE:0\n\
            #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-MAP:URI=\"{}\"\n",
            self.longest_segment().round().max(1.0),
            variant.initial_name(),
        );
        for (index, segment) in self.segments.iter().enumerate() {
            let name = variant.segment_name(index);
            playlist += &format!("#EXTINF:{:.6},\n{name}\n", segment.seconds);
        }
        playlist + "#EXT-X-ENDLIST\n"
    }

    fn duration(&self) -> f64 {
        self.segments.iter().map(|segment| segment.seconds).sum()
    }

    fn longest_segment(&self) -> f64 {
        let seconds = self.segments.iter().map(|segment| segment.seconds);
        seconds.fold(0.0, f64::max)
    }

    fn average_bit_rate(&self) -> f64 {
        let bytes: u64 = self.segments.iter().map(|segment| segment.bytes).sum();
        bytes as f64 * 8.0 / self.duration()
    }

    /// The highest rate of any segments in a row that together play for 0.5 to 1.5 times as
    /// long as the longest one, which is how RFC 8216 defines it. A short last segment alone
    /// says nothing about the connection that a player needs.
    fn peak_bit_rate(&self) -> f64 {
        let longest = self.longest_segment();
        let mut peak = self.average_bit_rate();
        for start in 0..self.segments.len() {
            let (mut seconds, mut bytes) = (0.0, 0);
            for segment in &self.segments[start..] {
                seconds += segment.seconds;
                bytes += segment.bytes;
                if seconds > 1.5 * longest {
                    break;
                }
                if seconds >= 0.5 * longest {
                    peak = peak.max(bytes as f64 * 8.0 / seconds);
                }
            }
        }
        peak
    }
}

/// Returns `None` for a segment that does not end with its last box, the one with the frames.
fn segment_size(file: &File) -> Option<u64> {
    let size = file.metadata().ok()?.len();
    let mut end = 0;
    // The type, an index for the picture and one for the sound, the table of the frames, and the
    // frames.
    for _ in 0..5 {
        // The size of the box and its type.
        let mut start = [0; 8];
        file.read_exact_at(&mut start, end).ok()?;
        let [a, b, c, d, kind @ ..] = start;
        end += u64::from(u32::from_be_bytes([a, b, c, d]));
        if &kind == b"mdat" {
            return (end == size).then_some(size);
        }
    }
    None
}

/// The seconds of each segment that a playlist names. `None` for one that does not play.
fn durations(playlist: &str) -> impl Iterator<Item = Option<f64>> {
    playlist
        .lines()
        .filter_map(|line| line.strip_prefix("#EXTINF:"))
        .map(|line| {
            let seconds = line.trim_end_matches(',').parse().ok();
            seconds.filter(|seconds: &f64| *seconds > 0.0 && seconds.is_finite())
        })
}

/// Names the codec as RFC 6381 says, by the profile and level in the start of a stream.
fn video_codec(initial: &[u8]) -> Option<String> {
    // The box with the settings of the decoder, and its version.
    const SETTINGS: &[u8] = b"avcC\x01";

    let start = initial
        .windows(SETTINGS.len())
        .position(|bytes| bytes == SETTINGS)?;
    let &[profile, constraints, level, ..] = &initial[start + SETTINGS.len()..] else {
        return None;
    };
    Some(format!("avc1.{profile:02x}{constraints:02x}{level:02x}"))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use tempfile::TempDir;

    use super::*;
    use crate::media::testing::{LIMITS, contents, source, text, video};

    /// With the bit rate for 30 frames in a second.
    fn variant(resolution: u32, width: u32, height: u32) -> Variant {
        let picture = video(width, height, 30.0);
        Variant {
            resolution,
            width,
            height,
            max_bit_rate: encoding::max_bit_rate((width, height), &picture) as u64,
        }
    }

    fn file_box(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let size = 8 + u32::try_from(content.len()).unwrap();
        [&size.to_be_bytes(), kind, content].concat()
    }

    /// The files of a stream with a segment of 6 seconds and one of 3, each with that many
    /// frames of 1000 bytes.
    fn made_files(variants: &[Variant]) -> TempDir {
        let directory = tempfile::tempdir().unwrap();
        let write = |name: String, content: &[u8]| {
            fs::write(directory.path().join(name), content).unwrap();
        };
        for variant in variants {
            write(
                variant.initial_name(),
                &file_box(b"avcC", b"\x01\x64\x00\x1f\xff"),
            );
            let mut playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n".to_owned();
            for (index, seconds) in [6, 3].into_iter().enumerate() {
                let name = variant.segment_name(index);
                playlist += &format!("#EXTINF:{seconds}.000000,\n{name}\n");
                let segment = [
                    file_box(b"styp", b"msdh"),
                    file_box(b"moof", &[0; 100]),
                    file_box(b"mdat", &vec![0; seconds * 1000]),
                ];
                write(name, &segment.concat());
            }
            write(
                variant.playlist_name(),
                (playlist + "#EXT-X-ENDLIST\n").as_bytes(),
            );
        }
        directory
    }

    #[test]
    fn makes_every_smaller_resolution_and_one_in_the_size_of_the_picture() {
        for (size, resolutions, expected) in [
            (
                (1920, 1080),
                vec![1080, 720, 360],
                vec![(1080, 1920, 1080), (720, 1280, 720), (360, 640, 360)],
            ),
            (
                (1280, 720),
                vec![360, 2160, 1080],
                vec![(360, 640, 360), (1080, 1280, 720)],
            ),
            ((640, 360), vec![1080, 720], vec![(720, 640, 360)]),
            (
                (1080, 1920),
                vec![720, 240],
                vec![(720, 720, 1280), (240, 240, 426)],
            ),
            // One line more than a resolution is above it.
            (
                (4096, 2176),
                vec![2160, 1080],
                vec![(2160, 4066, 2160), (1080, 2032, 1080)],
            ),
            ((33, 21), vec![360], vec![(360, 32, 20)]),
        ] {
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(resolution, width, height)| variant(resolution, width, height))
                .collect();
            let picture = video(size.0, size.1, 30.0);
            assert_eq!(variants(&picture, &resolutions), expected, "{size:?}");
        }
    }

    #[test]
    fn an_irregular_recording_gets_its_own_frame_rate() {
        let mut picture = video(1280, 720, 5.0);
        picture.motion.as_mut().unwrap().output_frame_rate = Some(28.5);
        let filters = endless(source(LIMITS), &picture);
        let expected = ",fps=fps=clip(28.5\\,10\\,60):start_time=0,";
        assert!(filters.starts_with(expected), "{filters}");
    }

    #[test]
    fn all_resolutions_come_from_one_run() {
        let contents = contents();
        let picture = contents.picture().unwrap();
        let variants = [variant(720, 1280, 720), variant(360, 640, 360)];
        let sound = contents.sound.as_ref();
        let options = output_options(source(LIMITS), picture, sound, 10.0, &variants);
        let options = text(&options);
        let (picture, options) = options.split_once("[video1] ").unwrap();
        assert!(picture.contains(
            ",fps=fps=clip(source_fps\\,10\\,60):start_time=0,tpad=stop=-1:stop_mode=clone,split=2"
        ));
        assert_eq!(
            options,
            "-filter_complex [1:1]aresample=async=1:first_pts=0\
            ,aformat=sample_rates=44100|48000:channel_layouts=mono|stereo\
            ,apad,asplit=2[sound0][sound1] \
            -map [video0] -maxrate:v:0 4461676 -bufsize:v:0 8923352 -map [sound0] \
            -map [video1] -maxrate:v:1 1577440 -bufsize:v:1 3154880 -map [sound1] \
            -map_metadata -1 -map_chapters -1 -threads 4 -t 3600 -t 10 \
            -c:v libx264 -preset veryfast -crf 23 -c:a aac \
            -sc_threshold 0 -force_key_frames expr:gte(t,n_forced*6) \
            -max_interleave_delta 0 -f hls -hls_time 6 -hls_playlist_type vod -hls_segment_type fmp4 \
            -hls_flags independent_segments -hls_fmp4_init_filename %v_init.mp4 \
            -hls_segment_filename output/%v_%05d.m4s \
            -var_stream_map v:0,name:720,a:0 v:1,name:360,a:1 output/%v.m3u8"
        );
    }

    #[test]
    fn a_single_variant_without_sound_names_its_own_start() {
        let picture = video(640, 360, 30.0);
        let variants = [variant(360, 640, 360)];
        let options = output_options(source(LIMITS), &picture, None, 10.0, &variants);
        let options = text(&options);
        assert!(options.contains("-hls_fmp4_init_filename 360_init.mp4 "));
        assert!(options.contains("-var_stream_map v:0,name:360 "));
        assert!(!options.contains("sound"));
    }

    #[test]
    fn playlists_come_after_the_files_they_name() {
        let variants = [variant(360, 640, 360), variant(1080, 1280, 720)];
        let directory = made_files(&variants);
        let report = "frame=12\nprogress=continue\nframe= 270\nfps=0.0\nprogress=end\n";
        let stages = finish(directory.path(), &variants, true, 9.0, 60, report).unwrap();

        fn names(stage: &[Product]) -> Vec<(&str, &str)> {
            let products = stage.iter();
            products
                .map(|p| (p.name.as_str(), p.content_type))
                .collect()
        }
        let playlist = "application/vnd.apple.mpegurl";
        let [files, playlists, master] = stages.as_slice() else {
            panic!("{stages:?}");
        };
        assert_eq!(
            names(files),
            [
                ("360_init.mp4", "video/mp4"),
                ("360_00000.m4s", "video/iso.segment"),
                ("360_00001.m4s", "video/iso.segment"),
                ("1080_init.mp4", "video/mp4"),
                ("1080_00000.m4s", "video/iso.segment"),
                ("1080_00001.m4s", "video/iso.segment"),
            ]
        );
        assert_eq!(
            names(playlists),
            [("360.m3u8", playlist), ("1080.m3u8", playlist)]
        );
        assert_eq!(names(master), [("master.m3u8", playlist)]);
        assert!(files.iter().all(|product| product.media.is_none()));
        let media = |width, height| {
            Some(Media {
                width: Some(width),
                height: Some(height),
                duration_seconds: Some(9.0),
                ..Media::default()
            })
        };
        assert_eq!(playlists[0].media, media(640, 360));
        assert_eq!(playlists[1].media, media(1280, 720));
        assert_eq!(master[0].media, media(1280, 720));

        assert_eq!(
            fs::read_to_string(directory.path().join("master.m3u8")).unwrap(),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n\
            #EXT-X-STREAM-INF:BANDWIDTH=8342,AVERAGE-BANDWIDTH=8228,RESOLUTION=640x360,\
            FRAME-RATE=30.000,CODECS=\"avc1.64001f,mp4a.40.2\"\n360.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=8342,AVERAGE-BANDWIDTH=8228,RESOLUTION=1280x720,\
            FRAME-RATE=30.000,CODECS=\"avc1.64001f,mp4a.40.2\"\n1080.m3u8\n"
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("360.m3u8")).unwrap(),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n\
            #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n\
            #EXT-X-MAP:URI=\"360_init.mp4\"\n#EXTINF:6.000000,\n360_00000.m4s\n\
            #EXTINF:3.000000,\n360_00001.m4s\n#EXT-X-ENDLIST\n"
        );
    }

    #[test]
    fn only_a_full_disk_postpones_an_incomplete_stream() {
        let explain =
            |is_disk_full| explain(incomplete("master.m3u8", "it is empty"), is_disk_full);
        assert!(matches!(explain(true), MediaError::Environment(_)));
        assert!(matches!(explain(false), MediaError::Failed(_)));
    }

    #[test]
    fn keeps_nothing_of_the_playlists_that_ffmpeg_wrote() {
        let variants = [variant(360, 640, 360)];
        let directory = made_files(&variants);
        let playlist = directory.path().join("360.m3u8");
        let text = fs::read_to_string(&playlist).unwrap();
        let text = text.replace("360_00001.m4s", "https://evil.example/1.m4s");
        fs::write(&playlist, text).unwrap();
        let outside = directory.path().join("outside");
        fs::write(&outside, "kept").unwrap();
        symlink(&outside, directory.path().join("master.m3u8")).unwrap();

        finish(directory.path(), &variants, false, 9.0, 60, "frame=1e308\n").unwrap();
        let text = fs::read_to_string(&playlist).unwrap();
        assert!(!text.contains("evil"), "{text}");
        let master = fs::read_to_string(directory.path().join("master.m3u8")).unwrap();
        assert!(master.contains("FRAME-RATE=60.000,"), "{master}");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "kept");
    }

    #[test]
    fn refuses_more_than_ffmpeg_makes() {
        let variants = [variant(360, 640, 360)];
        let directory = made_files(&variants);
        let check = |expected: &str| {
            let result = finish(directory.path(), &variants, false, 9.0, 60, "frame=270\n");
            assert_eq!(result.unwrap_err().to_string(), expected);
        };
        // Takes no space on the disk.
        let segment = File::options()
            .write(true)
            .open(directory.path().join("360_00000.m4s"))
            .unwrap();
        segment.write_all_at(b"\x04\0\0\0free", 0).unwrap();
        segment.write_all_at(b"\0\0\0\x08mdat", 1 << 26).unwrap();
        check("the segments of 360.m3u8 are too large");

        let [first, third] = [0, 2].map(|index| variants[0].segment_name(index));
        fs::copy(directory.path().join(first), directory.path().join(third)).unwrap();
        let playlist = format!("{}#EXT-X-ENDLIST\n", "#EXTINF:1.0,\n".repeat(4));
        fs::write(directory.path().join("360.m3u8"), playlist).unwrap();
        check("360.m3u8 names too many segments");

        let playlist = "#EXTINF:1e308,\n#EXT-X-ENDLIST\n";
        fs::write(directory.path().join("360.m3u8"), playlist).unwrap();
        check("360.m3u8 plays longer than the video");
    }

    #[test]
    fn does_not_store_a_stream_that_was_not_written_to_the_end() {
        type Damage = fn(&Path);
        let shorten = |path: &Path, bytes: u64| {
            let file = File::options().write(true).open(path).unwrap();
            let size = file.metadata().unwrap().len();
            file.set_len(size - bytes).unwrap();
        };
        let damages: [(&str, Damage); 5] = [
            ("no segment", |directory| {
                fs::remove_file(directory.join("360_00001.m4s")).unwrap();
            }),
            ("an empty segment", |directory| {
                fs::write(directory.join("360_00001.m4s"), "").unwrap();
            }),
            ("an empty start", |directory| {
                fs::write(directory.join("360_init.mp4"), "").unwrap();
            }),
            ("an empty playlist", |directory| {
                fs::write(directory.join("360.m3u8"), "").unwrap();
            }),
            ("a link", |directory| {
                let segment = directory.join("360_00001.m4s");
                fs::remove_file(&segment).unwrap();
                symlink(directory.join("360_00000.m4s"), segment).unwrap();
            }),
        ];
        let variants = [variant(360, 640, 360)];
        let check = |name: &str, damage: &dyn Fn(&Path)| {
            let directory = made_files(&variants);
            damage(directory.path());
            let result = finish(directory.path(), &variants, false, 9.0, 60, "frame=270\n");
            let error = result.unwrap_err();
            assert!(matches!(error, MediaError::Failed(_)), "{name}: {error:?}");
        };
        for (name, damage) in damages {
            check(name, &damage);
        }
        check("a short segment", &|directory| {
            shorten(&directory.join("360_00001.m4s"), 1);
        });
        check("a short playlist", &|directory| {
            shorten(&directory.join("360.m3u8"), 1);
        });
    }

    #[test]
    fn the_peak_ignores_a_short_last_segment() {
        let peak = |segments: &[(f64, u64)]| {
            let segments = segments
                .iter()
                .map(|&(seconds, bytes)| Segment { seconds, bytes })
                .collect();
            let made = MadeVariant {
                video_codec: String::new(),
                segments,
            };
            made.peak_bit_rate()
        };
        assert_eq!(peak(&[(6.0, 6000), (6.0, 12_000)]), 16_000.0);
        // Together with the segment before it, the last one counts.
        assert_eq!(peak(&[(6.0, 6000), (1.0, 8000)]), 16_000.0);
        assert_eq!(
            peak(&[(6.0, 6000), (6.0, 6000), (0.1, 1000)]),
            9180.327868852459
        );
        assert_eq!(peak(&[(0.4, 100)]), 2000.0);
    }
}
