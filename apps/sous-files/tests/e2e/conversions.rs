//! Every supported conversion. They need the ffmpeg of the Docker image, so these tests do
//! nothing when the built binary is tested.

use std::{io::Cursor, time::Duration};

use futures_util::future::join_all;
use image::{ImageFormat, Rgb, RgbImage, RgbaImage};
use serde_json::{Value, json};

use crate::{
    fixtures::{
        ANIMATION, EARLY_END, FASTER, Fixture, IMAGES, PITCH, SOUNDS, TILED_HEIC, TRANSPARENT_PNG,
        TURNED_JPEG, UNEVEN, VIDEO, VIDEOS,
    },
    support::{Database, SEAWEEDFS, Server, ServerConfig, WebhookReceiver, is_image_tested, text},
};

/// The name in a recipe, the extension, and the bytes that announce a color profile.
const IMAGE_FORMATS: [(&str, &str, &[u8]); 4] = [
    ("jpeg", "jpg", b"ICC_PROFILE"),
    ("png", "png", b"iCCP"),
    ("webp", "webp", b"ICCP"),
    ("avif", "avif", b"colrprof"),
];

/// The name in a recipe, and the codecs.
const VIDEO_FORMATS: [(&str, &str, &str); 2] = [("mp4", "h264", "aac"), ("webm", "vp9", "opus")];

/// The name in a recipe, the extension, the content type and the codec.
const AUDIO_FORMATS: [(&str, &str, &str, &str); 5] = [
    ("mp3", "mp3", "audio/mpeg", "mp3"),
    ("aac", "m4a", "audio/mp4", "aac"),
    ("opus", "opus", "audio/ogg", "opus"),
    ("flac", "flac", "audio/flac", "flac"),
    ("wav", "wav", "audio/wav", "pcm_s16le"),
];

/// The files of a test wait for each other, because only a few jobs run at a time. For each image
/// of an HDR video ffmpeg first computes a table of colors, which takes seconds on a slow machine.
const PATIENCE: Duration = Duration::from_secs(60);

/// A server with one recipe for all of its files.
struct Kitchen {
    server: Server,
    receiver: WebhookReceiver,
    _database: Database,
}

impl Kitchen {
    async fn open(patterns: &[&str], jobs: &str) -> Self {
        let recipe = format!("[[recipe]]\nname = \"all\"\nmatch = {patterns:?}\n{jobs}");
        let database = Database::new();
        let mut receiver = WebhookReceiver::start().await;
        receiver.patience = PATIENCE;
        let server = ServerConfig::new(&database, &receiver)
            .set("RECIPES", recipe)
            .start()
            .await;
        Self {
            server,
            receiver,
            _database: database,
        }
    }

    /// Uploads a file and returns what `file.ready` says about it.
    async fn process(&self, fixture: &Fixture) -> Value {
        let client = self.server.client();
        let id = client.upload(&fixture.upload_request(), fixture.file).await;
        let ready = self.receiver.first_try(&id, "file.ready").await;
        let data = ready.event["data"].clone();
        fixture.check_media(&data["file"]["media"]);
        data
    }

    /// Runs ffmpeg or ffprobe on a file.
    fn run(&self, command: &str, file: &[u8]) -> Vec<u8> {
        let command: Vec<_> = command.split_whitespace().collect();
        self.server.pipe_through(&command, file)
    }

    /// What ffprobe says about the streams of a file.
    fn streams(&self, file: &[u8]) -> Vec<Value> {
        let command = "ffprobe -v error -of json -count_packets -show_entries \
            stream=codec_name,width,height,pix_fmt,sample_aspect_ratio,color_space,channels,\
            nb_read_packets pipe:0";
        let answer: Value = serde_json::from_slice(&self.run(command, file)).unwrap();
        answer["streams"].as_array().unwrap().clone()
    }

    /// Checks the streams, the picture and the sound of a video.
    fn check_video(&self, file: &[u8], fixture: &Fixture, size: (u32, u32), codecs: [&str; 2]) {
        let name = fixture.name;
        let streams = self.streams(file);
        let has_sound = fixture.audio_codec.is_some();
        assert_eq!(streams.len(), if has_sound { 2 } else { 1 }, "{name}");
        let video = &streams[0];
        assert_eq!(video["codec_name"], codecs[0], "{name}");
        assert_eq!(video["pix_fmt"], "yuv420p", "{name}");
        assert_eq!(video["color_space"], "bt709", "{name}");
        assert_eq!(
            (&video["width"], &video["height"]),
            (&json!(size.0), &json!(size.1))
        );

        let command = "ffmpeg -v error -i pipe:0 -ss 1 -frames:v 1 -update 1 -c:v png \
            -pix_fmt rgb24 -f image2 pipe:1";
        if name != ANIMATION.name {
            // After one second it is another picture.
            let frame = self.run(command, file);
            let frame = image::load_from_memory_with_format(&frame, ImageFormat::Png).unwrap();
            fixture.check_pixels(&frame.to_rgba8(), false, name);
        }
        if let Some(count) = fixture.pictures {
            assert_eq!(self.count_pictures(file), count, "{name}");
        }
        if has_sound {
            assert_eq!(streams[1]["codec_name"], codecs[1], "{name}");
            self.check_sound(file, fixture);
        }
    }

    /// Counts how often the middle of a video changes between dark and bright.
    fn count_pictures(&self, file: &[u8]) -> usize {
        const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
        let command = "ffmpeg -v error -i pipe:0 -vf crop=iw/16:ih/16 -c:v png -pix_fmt gray \
            -f image2 -update 1 pipe:1";
        let frames = self.run(command, file);
        let starts = frames
            .windows(SIGNATURE.len())
            .enumerate()
            .filter_map(|(index, bytes)| (bytes == SIGNATURE).then_some(index));
        let mut are_bright: Vec<_> = starts
            .map(|start| {
                let frame = image::load_from_memory_with_format(&frames[start..], ImageFormat::Png);
                frame.unwrap().to_luma8().get_pixel(0, 0)[0] > 128
            })
            .collect();
        are_bright.dedup();
        are_bright.len()
    }

    /// Checks the pitch and the length of the sound.
    fn check_sound(&self, file: &[u8], fixture: &Fixture) {
        const RATE: f64 = 8000.0;
        let command = "ffmpeg -v error -i pipe:0 -ac 1 -ar 8000 -c:a pcm_s16le -f wav pipe:1";
        let wave = self.run(command, file);
        let start = wave.windows(4).position(|bytes| bytes == b"data").unwrap() + 8;
        let samples: Vec<_> = wave[start..]
            .as_chunks()
            .0
            .iter()
            .map(|bytes| i16::from_le_bytes(*bytes))
            .collect();
        let seconds = samples.len() as f64 / RATE;
        fixture.check_duration(&json!(seconds));
        let is_rising = |pair: &&[i16]| pair[0] < 0 && pair[1] >= 0;
        let pitch = samples.windows(2).filter(is_rising).count() as f64 / seconds;
        assert!((pitch - PITCH).abs() < 10.0, "{}: {pitch} Hz", fixture.name);
    }
}

fn convert_job(format: &str) -> String {
    format!("[[recipe.job]]\nname = \"{format}\"\nkind = \"convert\"\nformat = \"{format}\"\n")
}

fn outputs(job: &Value) -> &Vec<Value> {
    assert_eq!(job["status"], "completed", "{job:#}");
    job["outputs"].as_array().unwrap()
}

/// Compares an output with its file in the bucket, and returns the file.
async fn download(
    data: &Value,
    output: &Value,
    name: &str,
    content_type: &str,
    size: Option<(u32, u32)>,
) -> Vec<u8> {
    let key = format!("{}.outputs/{name}", text(&data["upload"]["key"]));
    let (stored_type, file) = SEAWEEDFS.get(&key).await;
    let expected = json!({
        "key": key,
        "content_type": content_type,
        "size": file.len(),
        "width": size.map(|(width, _)| width),
        "height": size.map(|(_, height)| height),
        "duration_seconds": output["duration_seconds"],
    });
    assert_eq!(*output, expected);
    assert_eq!(stored_type, content_type);
    for private in ["SecretCam", "SecretTitle", "Exif", "EXIF", "eXIf"] {
        assert!(!contains(&file, private.as_bytes()), "{key} has metadata");
    }
    file
}

/// Only files with several pictures have these parts, in WebP and in AVIF.
fn is_animated(file: &[u8]) -> bool {
    contains(file, b"ANMF") || contains(file, b"moov")
}

fn contains(file: &[u8], text: &[u8]) -> bool {
    file.windows(text.len()).any(|bytes| bytes == text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn makes_images_of_images() {
    makes_images_of(&IMAGES).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn makes_images_of_videos() {
    makes_images_of(&[&VIDEOS[..], &[EARLY_END]].concat()).await;
}

async fn makes_images_of(fixtures: &[Fixture]) {
    if !is_image_tested() {
        return;
    }
    let thumbnail_job = |format: &str| {
        format!(
            "[[recipe.job]]\nname = \"{format}-small\"\nkind = \"thumbnail\"\n\
             format = \"{format}\"\nsizes = [50, 2000]\n"
        )
    };
    let jobs = IMAGE_FORMATS.map(|(format, ..)| convert_job(format) + &thumbnail_job(format));
    let kitchen = Kitchen::open(&["image/*", "video/*"], &jobs.concat()).await;
    join_all(fixtures.iter().map(async |fixture| {
        let data = kitchen.process(fixture).await;
        check_images(&kitchen, fixture, &data).await;
    }))
    .await;
}

async fn check_images(kitchen: &Kitchen, fixture: &Fixture, data: &Value) {
    let (width, height) = fixture.size.unwrap();
    let longer = f64::from(width.max(height));
    let small = [width, height].map(|side| (f64::from(side) * 50.0 / longer).round() as u32);
    let mut jobs = data["jobs"].as_array().unwrap().iter();
    for (format, extension, profile_marker) in IMAGE_FORMATS {
        for (job, sizes) in [
            (format.to_owned(), vec![("file", (width, height))]),
            // An image is never enlarged.
            (
                format!("{format}-small"),
                vec![("50", small.into()), ("2000", (width, height))],
            ),
        ] {
            let ended = jobs.next().unwrap();
            assert_eq!(ended["name"], job);
            let made = outputs(ended);
            assert_eq!(made.len(), sizes.len());
            for (made, (name, size)) in made.iter().zip(sizes) {
                let name = format!("{job}/{name}.{extension}");
                let content_type = format!("image/{format}");
                let file = download(data, made, &name, &content_type, Some(size)).await;
                assert_eq!(made["duration_seconds"], json!(null));

                let keeps_alpha = format != "jpeg";
                let has_alpha = fixture.has_alpha && keeps_alpha;
                let pixels = decode(kitchen, format, &file, has_alpha);
                assert_eq!(pixels.dimensions(), size, "{name}");
                fixture.check_pixels(&pixels, keeps_alpha, &format!("{}: {name}", fixture.name));
                let has_profile = contains(&file, profile_marker);
                assert_eq!(has_profile, fixture.has_profile, "{name}");
                assert!(!is_animated(&file), "{}: {name}", fixture.name);
            }
        }
    }
    assert_eq!(jobs.next(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn cuts_squares_from_the_center() {
    if !is_image_tested() {
        return;
    }
    let jobs = IMAGE_FORMATS.map(|(format, ..)| {
        format!(
            "[[recipe.job]]\nname = \"{format}\"\nkind = \"thumbnail\"\nformat = \"{format}\"\n\
             sizes = [64, 2000]\nfit = \"cover\"\n"
        )
    });
    let kitchen = Kitchen::open(&["image/*", "video/*"], &jobs.concat()).await;
    let changing_size = IMAGES
        .iter()
        .find(|image| image.name == "changing-size.avif");
    let fixtures = [TURNED_JPEG, TRANSPARENT_PNG, TILED_HEIC, VIDEO];
    join_all(fixtures.iter().chain(changing_size).map(async |fixture| {
        let data = kitchen.process(fixture).await;
        check_squares(&kitchen, fixture, &data).await;
    }))
    .await;
}

async fn check_squares(kitchen: &Kitchen, fixture: &Fixture, data: &Value) {
    let (width, height) = fixture.size.unwrap();
    let jobs = data["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), IMAGE_FORMATS.len());
    for (job, (format, extension, profile_marker)) in jobs.iter().zip(IMAGE_FORMATS) {
        let made = outputs(job);
        assert_eq!(made.len(), 2);
        // A square is never enlarged.
        for (made, (name, side)) in made.iter().zip([(64, 64), (2000, width.min(height))]) {
            let name = format!("{format}/{name}.{extension}");
            let content_type = format!("image/{format}");
            let size = (side, side);
            let file = download(data, made, &name, &content_type, Some(size)).await;
            let keeps_alpha = format != "jpeg";
            let pixels = decode(kitchen, format, &file, fixture.has_alpha && keeps_alpha);
            let name = format!("{}: {name}", fixture.name);
            assert_eq!(pixels.dimensions(), size, "{name}");
            fixture.check_pixels(&pixels, keeps_alpha, &name);
            check_center(&pixels, &name);
            if fixture.has_alpha {
                check_hole(&pixels, &name);
            }
            assert!(!is_animated(&file), "{name}");
            assert_eq!(
                contains(&file, profile_marker),
                fixture.has_profile,
                "{name}"
            );
        }
    }
}

/// The four quarters of a picture meet in its center.
fn check_center(pixels: &RgbaImage, name: &str) {
    let side = pixels.width();
    // From red to green, and from red to blue.
    let column = (0..side).position(|x| {
        let pixel = pixels.get_pixel(x, side / 5);
        pixel[1] > pixel[0]
    });
    let row = (0..side).position(|y| {
        let pixel = pixels.get_pixel(side / 5, y);
        pixel[2] > pixel[0]
    });
    for found in [column, row] {
        let distance = found.unwrap().abs_diff(side as usize / 2);
        assert!(distance <= 2, "{name}: {column:?} {row:?} of {side}");
    }
}

/// The hole is a quarter as wide as the landscape picture, and so a third as wide as its square. In
/// a picture that was squeezed into a square, it would still be a quarter.
fn check_hole(pixels: &RgbaImage, name: &str) {
    let side = pixels.width();
    let is_hole = |x: &u32| {
        let [red, _, blue, alpha] = pixels.get_pixel(*x, side / 2).0;
        // White where the format has no transparency.
        alpha < 64 || (red > 200 && blue > 200)
    };
    let width = (0..side).filter(is_hole).count();
    let distance = width.abs_diff(side as usize / 3);
    assert!(distance <= 2, "{name}: {width} of {side}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn less_quality_makes_smaller_images() {
    if !is_image_tested() {
        return;
    }
    let formats = ["jpeg", "webp", "avif"];
    let jobs = formats.map(|format| {
        let job = |name: &str, options: &str| {
            format!(
                "[[recipe.job]]\nname = \"{format}-{name}\"\nformat = \"{format}\"\n{options}\n"
            )
        };
        job("low", "kind = \"convert\"\nquality = 30")
            + &job("usual", "kind = \"convert\"")
            + &job("high", "kind = \"convert\"\nquality = 100")
            // At this size it is the same image as that of the first job.
            + &job("small", "kind = \"thumbnail\"\nquality = 30\nsizes = [320]")
    });
    let kitchen = Kitchen::open(&["image/png"], &jobs.concat()).await;

    // Has details everywhere, of which an encoder can leave out some.
    let picture = RgbImage::from_fn(320, 240, |x, y| {
        let wave = |step: u32| (127.0 + 120.0 * f64::from(x * y / step).sin()) as u8;
        Rgb([wave(40), wave(60), wave(90)])
    });
    let mut file = Cursor::new(Vec::new());
    picture.write_to(&mut file, ImageFormat::Png).unwrap();
    let fixture = Fixture {
        name: "waves.png",
        file: file.into_inner().leak(),
        has_alpha: false,
        ..TRANSPARENT_PNG
    };
    let data = kitchen.process(&fixture).await;
    let jobs = data["jobs"].as_array().unwrap();
    for (jobs, format) in jobs.chunks(4).zip(formats) {
        let sizes: Vec<_> = jobs
            .iter()
            .map(|job| outputs(job)[0]["size"].as_u64().unwrap())
            .collect();
        let [low, usual, high, small] = sizes[..] else {
            panic!("{data:#}");
        };
        assert!(low < usual && usual < high, "{format}: {sizes:?}");
        assert_eq!(small, low, "{format}");
    }
}

/// Decodes without ffmpeg where that is possible.
fn decode(kitchen: &Kitchen, format: &str, file: &[u8], has_alpha: bool) -> RgbaImage {
    let png;
    let (format, file) = match format {
        "jpeg" => (ImageFormat::Jpeg, file),
        "png" => (ImageFormat::Png, file),
        "webp" => (ImageFormat::WebP, file),
        _ => {
            // The transparency of an AVIF file is a stream of its own.
            let graph = if has_alpha {
                "[0:0][0:1]alphamerge,format=rgba"
            } else {
                "[0:0]format=rgb24"
            };
            let command = format!(
                "ffmpeg -v error -i pipe:0 -filter_complex {graph} -frames:v 1 -update 1 \
                 -c:v png -f image2 pipe:1"
            );
            png = kitchen.run(&command, file);
            (ImageFormat::Png, png.as_slice())
        }
    };
    image::load_from_memory_with_format(file, format)
        .unwrap()
        .to_rgba8()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn converts_videos_and_animations_to_video() {
    if !is_image_tested() {
        return;
    }
    let jobs = VIDEO_FORMATS.map(|(format, ..)| convert_job(format));
    let kitchen = Kitchen::open(&["video/*", "image/gif"], &jobs.concat()).await;
    for fixture in VIDEOS.iter().chain([&ANIMATION, &UNEVEN, &FASTER]) {
        let data = kitchen.process(fixture).await;
        let jobs = data["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), VIDEO_FORMATS.len());
        for (job, (format, video_codec, audio_codec)) in jobs.iter().zip(VIDEO_FORMATS) {
            let [output] = outputs(job).as_slice() else {
                panic!("{job:#}");
            };
            let name = format!("{format}/file.{format}");
            let content_type = format!("video/{format}");
            let file = download(&data, output, &name, &content_type, fixture.size).await;
            fixture.check_duration(&output["duration_seconds"]);
            let size = fixture.size.unwrap();
            kitchen.check_video(&file, fixture, size, [video_codec, audio_codec]);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn converts_videos_and_sound_to_audio() {
    if !is_image_tested() {
        return;
    }
    let jobs = AUDIO_FORMATS.map(|(format, ..)| convert_job(format));
    let kitchen = Kitchen::open(&["video/*", "audio/*"], &jobs.concat()).await;
    for fixture in SOUNDS.iter().chain(&VIDEOS) {
        let data = kitchen.process(fixture).await;
        let jobs = data["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), AUDIO_FORMATS.len());
        for (job, (format, extension, content_type, codec)) in jobs.iter().zip(AUDIO_FORMATS) {
            if fixture.audio_codec.is_none() {
                assert_eq!(job["error"]["code"], "missing_track");
                assert_eq!(job["attempts"], 1);
                continue;
            }
            let [output] = outputs(job).as_slice() else {
                panic!("{job:#}");
            };
            let name = format!("{format}/file.{extension}");
            let file = download(&data, output, &name, content_type, None).await;
            fixture.check_duration(&output["duration_seconds"]);
            let [stream] = kitchen.streams(&file).try_into().unwrap();
            assert_eq!(stream["codec_name"], codec, "{}", fixture.name);
            kitchen.check_sound(&file, fixture);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn makes_streams_of_videos() {
    if !is_image_tested() {
        return;
    }
    let job = "[[recipe.job]]\nname = \"stream\"\nkind = \"hls\"\nresolutions = [144, 1080, 720]\n";
    let kitchen = Kitchen::open(&["video/*"], job).await;
    for fixture in VIDEOS.iter().chain([&EARLY_END, &UNEVEN, &FASTER]) {
        let data = kitchen.process(fixture).await;
        let [job] = data["jobs"].as_array().unwrap().as_slice() else {
            panic!("{data:#}");
        };
        check_stream(&kitchen, fixture, &data, outputs(job)).await;
    }
}

/// None of the videos is larger than 720, so that is the resolution of the original.
async fn check_stream(kitchen: &Kitchen, fixture: &Fixture, data: &Value, outputs: &[Value]) {
    const PLAYLIST: &str = "application/vnd.apple.mpegurl";
    let [small, large, master] = outputs else {
        panic!("{outputs:#?}");
    };
    let size = fixture.size.unwrap();
    let shorter = size.0.min(size.1);
    let shrink = |side: u32| side * 144 / shorter;
    let mut variants = Vec::new();
    for (output, resolution, size) in [
        (small, 144, (shrink(size.0), shrink(size.1))),
        (large, 720, size),
    ] {
        let name = format!("stream/{resolution}.m3u8");
        let playlist = download(data, output, &name, PLAYLIST, Some(size)).await;
        fixture.check_duration(&output["duration_seconds"]);
        let playlist = String::from_utf8(playlist).unwrap();
        check_variant(kitchen, fixture, data, &playlist, size).await;
        variants.push((format!("{resolution}.m3u8"), size));
    }

    let playlist = download(data, master, "stream/master.m3u8", PLAYLIST, Some(size)).await;
    let playlist = String::from_utf8(playlist).unwrap();
    let lines: Vec<_> = playlist.lines().filter(|line| !line.is_empty()).collect();
    let entries: Vec<_> = lines
        .windows(2)
        .filter_map(|pair| Some((pair[0].strip_prefix("#EXT-X-STREAM-INF:")?, pair[1])))
        .collect();
    assert_eq!(entries.len(), variants.len(), "{playlist}");
    for (attributes, uri) in entries {
        let (_, (width, height)) = variants.iter().find(|(name, _)| name == uri).unwrap();
        assert!(attributes.contains("BANDWIDTH="), "{playlist}");
        assert!(
            attributes.contains(&format!("RESOLUTION={width}x{height}")),
            "{playlist}"
        );
        assert!(attributes.contains("CODECS=\"avc1."), "{playlist}");
        let has_sound = attributes.contains("mp4a.40.2");
        assert_eq!(has_sound, fixture.audio_codec.is_some(), "{playlist}");
    }
}

/// Plays a variant like a player: the initialization file, then every segment.
async fn check_variant(
    kitchen: &Kitchen,
    fixture: &Fixture,
    data: &Value,
    playlist: &str,
    size: (u32, u32),
) {
    assert!(playlist.ends_with("#EXT-X-ENDLIST\n"), "{playlist}");
    let folder = format!("{}.outputs/stream", text(&data["upload"]["key"]));
    let start = playlist
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-MAP:URI=\""));
    let segments = playlist.lines().filter(|line| !line.starts_with('#'));
    let names: Vec<_> = start
        .map(|start| start.trim_end_matches('"'))
        .into_iter()
        .chain(segments)
        .collect();
    let seconds = fixture.seconds.unwrap();
    assert_eq!(
        names.len(),
        1 + (seconds / 6.0).ceil() as usize,
        "{playlist}"
    );
    let lengths = playlist.lines().filter_map(|line| {
        let length = line.strip_prefix("#EXTINF:")?.trim_end_matches(',');
        length.parse::<f64>().ok()
    });
    fixture.check_duration(&json!(lengths.sum::<f64>()));

    let mut file = Vec::new();
    let mut start = Vec::new();
    for name in names {
        let (content_type, bytes) = SEAWEEDFS.get(&format!("{folder}/{name}")).await;
        file.extend(&bytes);
        if content_type == "video/mp4" {
            start = bytes;
            continue;
        }
        assert_eq!(content_type, "video/iso.segment");
        for stream in kitchen.streams(&[start.as_slice(), &bytes].concat()) {
            let has_packets = stream["nb_read_packets"].is_string();
            assert!(has_packets, "{} {name}: {stream}", fixture.name);
        }
    }
    kitchen.check_video(&file, fixture, size, ["h264", "aac"]);
}
