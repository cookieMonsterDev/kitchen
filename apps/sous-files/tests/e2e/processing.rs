//! Jobs on images. Most of these tests need the ffmpeg of the Docker image, and do nothing
//! when the built binary is tested.

use std::{
    fs::{self, Permissions},
    io::Cursor,
    os::unix::fs::PermissionsExt,
};

use futures_util::future::join_all;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde_json::{Value, json};

use crate::support::{
    COMPLETION_EVENTS, Database, GARAGE, SEAWEEDFS, Server, ServerConfig, WebhookReceiver,
    eventually, is_image_tested, send_file, text, unique_key, upload_request,
};

/// Makes a small WebP image of every picture.
const THUMBNAIL: &str = r#"
    [[recipe]]
    name = "photo"
    match = ["image/*"]

    [[recipe.job]]
    name = "small"
    kind = "thumbnail"
    format = "webp"
    sizes = [50, 100]
"#;

/// An image from `fixtures/`, which describes them. All show four quarters of these colors.
struct Fixture {
    name: &'static str,
    file: &'static [u8],
    content_type: &'static str,
    size: (u32, u32),
    has_alpha: bool,
    has_profile: bool,
}

/// Top left, top right, bottom left, bottom right.
const QUARTERS: [[u8; 3]; 4] = [[200, 40, 40], [40, 160, 60], [40, 70, 200], [230, 200, 40]];

/// The bottom right quarter when it is half transparent and shown on white.
const PALE_QUARTER: [u8; 3] = [242, 227, 147];

const TRANSPARENT_PNG: Fixture = Fixture {
    name: "transparency.png",
    file: include_bytes!("fixtures/transparency.png"),
    content_type: "image/png",
    size: (320, 240),
    has_alpha: true,
    has_profile: false,
};

const TILED_HEIC: Fixture = Fixture {
    name: "tiles-orientation-6.heic",
    file: include_bytes!("fixtures/tiles-orientation-6.heic"),
    content_type: "image/heic",
    size: (900, 1300),
    has_alpha: false,
    has_profile: true,
};

const FIXTURES: [Fixture; 7] = [
    Fixture {
        name: "orientation-6-gps.jpg",
        file: include_bytes!("fixtures/orientation-6-gps.jpg"),
        content_type: "image/jpeg",
        size: (240, 320),
        has_alpha: false,
        has_profile: false,
    },
    Fixture {
        name: "display-p3.jpg",
        file: include_bytes!("fixtures/display-p3.jpg"),
        content_type: "image/jpeg",
        size: (320, 240),
        has_alpha: false,
        has_profile: true,
    },
    TRANSPARENT_PNG,
    Fixture {
        name: "transparency.webp",
        file: include_bytes!("fixtures/transparency.webp"),
        content_type: "image/webp",
        ..TRANSPARENT_PNG
    },
    Fixture {
        name: "opaque.avif",
        file: include_bytes!("fixtures/opaque.avif"),
        content_type: "image/avif",
        size: (320, 240),
        has_alpha: false,
        has_profile: false,
    },
    TILED_HEIC,
    Fixture {
        name: "animation.gif",
        file: include_bytes!("fixtures/animation.gif"),
        content_type: "image/gif",
        size: (160, 120),
        has_alpha: false,
        has_profile: false,
    },
];

/// The name in a recipe, the extension, and the bytes that announce a color profile.
const FORMATS: [(&str, &str, &[u8]); 4] = [
    ("jpeg", "jpg", b"ICC_PROFILE"),
    ("png", "png", b"iCCP"),
    ("webp", "webp", b"ICCP"),
    ("avif", "avif", b"colrprof"),
];

impl Fixture {
    fn upload_request(&self) -> Value {
        let mut request = upload_request(self.file);
        request["key"] = json!(unique_key(self.name));
        request["content_type"] = json!(self.content_type);
        request
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn converts_every_format_to_every_other() {
    if !is_image_tested() {
        return;
    }
    let mut recipes = "[[recipe]]\nname = \"all\"\nmatch = [\"image/*\"]\n".to_owned();
    for (format, ..) in FORMATS {
        recipes += &format!(
            "[[recipe.job]]\nname = \"{format}\"\nkind = \"convert\"\nformat = \"{format}\"\n\
             [[recipe.job]]\nname = \"{format}-small\"\nkind = \"thumbnail\"\n\
             format = \"{format}\"\nsizes = [50, 2000]\n"
        );
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", recipes)
        .start()
        .await;
    join_all(FIXTURES.iter().map(async |fixture| {
        let id = server
            .client()
            .upload(&fixture.upload_request(), fixture.file)
            .await;
        let ready = receiver.first_try(&id, "file.ready").await;
        check_conversions(&server, fixture, &ready.event["data"]).await;
    }))
    .await;
}

async fn check_conversions(server: &Server, fixture: &Fixture, data: &Value) {
    let (width, height) = fixture.size;
    let is_animated = fixture.content_type == "image/gif";
    let media = json!({
        "width": width,
        "height": height,
        "duration_seconds": is_animated.then_some(2.0),
        "video_codec": is_animated.then_some("gif"),
        "audio_codec": null,
    });
    assert_eq!(data["file"]["media"], media, "{}", fixture.name);

    let longer = width.max(height);
    let small = (
        (f64::from(width) * 50.0 / f64::from(longer)).round() as u32,
        (f64::from(height) * 50.0 / f64::from(longer)).round() as u32,
    );
    let mut jobs = data["jobs"].as_array().unwrap().iter();
    for (format, extension, profile_marker) in FORMATS {
        for (job, outputs) in [
            (format.to_owned(), vec![("file", fixture.size)]),
            // An image is never enlarged.
            (
                format!("{format}-small"),
                vec![("50", small), ("2000", fixture.size)],
            ),
        ] {
            let ended = jobs.next().unwrap();
            assert_eq!(ended["name"], job);
            assert_eq!(ended["status"], "completed", "{}: {ended:#}", fixture.name);
            let made = ended["outputs"].as_array().unwrap();
            assert_eq!(made.len(), outputs.len());
            for (made, (name, size)) in made.iter().zip(outputs) {
                let key = format!(
                    "{}.outputs/{job}/{name}.{extension}",
                    text(&data["upload"]["key"])
                );
                let (content_type, file) = SEAWEEDFS.get(&key).await;
                let expected = json!({
                    "key": key,
                    "content_type": format!("image/{format}"),
                    "size": file.len(),
                    "width": size.0,
                    "height": size.1,
                    "duration_seconds": null,
                });
                assert_eq!(*made, expected);
                assert_eq!(content_type, format!("image/{format}"));

                let has_alpha = fixture.has_alpha && format != "jpeg";
                let pixels = decode(server, format, &file, has_alpha);
                assert_eq!(pixels.dimensions(), size, "{key}");
                check_pixels(&pixels, fixture, has_alpha, &key);
                assert_eq!(
                    contains(&file, profile_marker),
                    fixture.has_profile,
                    "{key}"
                );
                for private in [b"SecretCam".as_slice(), b"Exif", b"EXIF", b"eXIf"] {
                    assert!(!contains(&file, private), "{key} has metadata");
                }
            }
        }
    }
    assert_eq!(jobs.next(), None);
}

/// Decodes without ffmpeg where that is possible.
fn decode(server: &Server, format: &str, file: &[u8], has_alpha: bool) -> RgbaImage {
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
            let command: Vec<_> = command.split_whitespace().collect();
            png = server.pipe_through(&command, file);
            (ImageFormat::Png, png.as_slice())
        }
    };
    image::load_from_memory_with_format(file, format)
        .unwrap()
        .to_rgba8()
}

fn check_pixels(pixels: &RgbaImage, fixture: &Fixture, has_alpha: bool, key: &str) {
    let (width, height) = pixels.dimensions();
    let mut colors = QUARTERS.map(|[red, green, blue]| [red, green, blue, 255]);
    let mut center = None;
    if has_alpha {
        colors[3][3] = 128;
        center = Some(0);
    } else if fixture.has_alpha {
        let [red, green, blue] = PALE_QUARTER;
        colors[3] = [red, green, blue, 255];
    }
    for (index, expected) in colors.into_iter().enumerate() {
        let (column, row) = (index as u32 % 2, index as u32 / 2);
        let pixel = pixels.get_pixel(width * (1 + 3 * column) / 5, height * (1 + 3 * row) / 5);
        assert!(
            is_close(*pixel, expected),
            "{key}: {pixel:?}, not {expected:?}"
        );
    }
    let middle = pixels.get_pixel(width / 2, height / 2);
    if let Some(alpha) = center {
        assert_eq!(middle[3], alpha, "{key}");
    } else if fixture.has_alpha {
        assert!(is_close(*middle, [255; 4]), "{key}: {middle:?}");
    }
}

fn is_close(pixel: Rgba<u8>, expected: [u8; 4]) -> bool {
    pixel
        .0
        .iter()
        .zip(expected)
        .all(|(value, expected)| value.abs_diff(expected) <= 6)
}

fn contains(file: &[u8], text: &[u8]) -> bool {
    file.windows(text.len()).any(|bytes| bytes == text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn reports_jobs_in_events_and_answers() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", THUMBNAIL)
        .start()
        .await;
    let client = server.client();
    let mut request = TRANSPARENT_PNG.upload_request();
    request["bucket"] = json!(GARAGE.alias);
    let created = client.create_new(&request).await;
    assert_eq!(created["recipe"], "photo");
    let id = text(&created["id"]);
    let status = send_file(&created["request"], TRANSPARENT_PNG.file).await;
    assert!(status.is_success());
    client.check(id).await.expect(202);

    let types = ["upload.completed", "job.completed", "file.ready"];
    let read = client.wait_until_delivered(id, &types).await;
    let job = &read["jobs"][0];
    let mut outputs = Vec::new();
    for (size, width, height) in [(50, 50, 38), (100, 100, 75)] {
        let key = format!("{}.outputs/small/{size}.webp", text(&request["key"]));
        outputs.push(json!({
            "size": GARAGE.get(&key).await.1.len(),
            "key": key,
            "content_type": "image/webp",
            "width": width,
            "height": height,
            "duration_seconds": null,
        }));
    }
    let expected = json!({
        "id": job["id"],
        "name": "small",
        "kind": "thumbnail",
        "status": "completed",
        "attempts": 1,
        "outputs": outputs,
        "error": null,
        "finished_at": job["finished_at"],
    });
    assert!(text(&job["id"]).starts_with("job_"));
    assert_eq!(read["jobs"], json!([expected]));
    let media = json!({
        "width": 320,
        "height": 240,
        "duration_seconds": null,
        "video_codec": null,
        "audio_codec": null,
    });
    assert_eq!(read["file"]["media"], media);

    let [completed, ended, ready] = types.map(async |kind| receiver.first_try(id, kind).await);
    let completed = &completed.await.event["data"];
    assert_eq!(completed["file"]["media"], json!(null));
    let (upload, file) = (&completed["upload"], &read["file"]);
    assert_eq!(upload["recipe"], "photo");
    let expected = json!({ "upload": upload, "file": file, "job": job });
    assert_eq!(ended.await.event["data"], expected);
    let expected = json!({ "upload": upload, "file": file, "jobs": [job] });
    assert_eq!(ready.await.event["data"], expected);

    let retry = client.retry_job(text(&job["id"])).await;
    retry.expect_error(409, "job_not_failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn retries_a_failed_job() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver).set("RECIPES", THUMBNAIL);
    let server = config.clone().set("MAX_IMAGE_PIXELS", 1000).start().await;
    let id = server
        .client()
        .upload(&TRANSPARENT_PNG.upload_request(), TRANSPARENT_PNG.file)
        .await;
    let failed = receiver.first_try(&id, "job.failed").await;
    let job = &failed.event["data"]["job"];
    assert_eq!(job["error"]["code"], "limit_exceeded");
    assert_eq!((&job["attempts"], &job["outputs"]), (&json!(1), &json!([])));
    let ready = receiver.first_try(&id, "file.ready").await;
    assert_eq!(ready.event["data"]["jobs"], json!([job]));
    assert_eq!(ready.event["data"]["upload"]["status"], "completed");
    server.stop();

    let server = config.start().await;
    let client = server.client();
    let retried = client.retry_job(text(&job["id"])).await.expect(202);
    assert_eq!(retried["status"], "pending");
    let types = [
        "upload.completed",
        "job.failed",
        "file.ready",
        "job.completed",
        "file.ready",
    ];
    let read = client.wait_until_delivered(&id, &types).await;
    assert_eq!(read["jobs"][0]["id"], job["id"]);
    assert_eq!(read["jobs"][0]["status"], "completed");
    let ready = &receiver.tries(&id, "file.ready", 2).await[1];
    assert_eq!(ready.event["data"]["jobs"], read["jobs"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn tells_damaged_images_from_untidy_ones() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", THUMBNAIL)
        .start()
        .await;
    let upload = async |fixture: &Fixture, file: &[u8]| {
        let mut request = fixture.upload_request();
        request["size"] = json!(file.len());
        server.client().upload(&request, file).await
    };
    for fixture in [&TRANSPARENT_PNG, &TILED_HEIC] {
        let id = upload(fixture, &fixture.file[..fixture.file.len() / 2]).await;
        let failed = receiver.first_try(&id, "job.failed").await;
        let job = &failed.event["data"]["job"];
        assert_eq!(job["error"]["code"], "invalid_file", "{}", fixture.name);
        assert_eq!(job["attempts"], 1);
    }
    // Some programs and phones write something after the end of an image.
    for fixture in [&TRANSPARENT_PNG, &FIXTURES[0]] {
        for tail in [b"\n".as_slice(), &fixture.file[..fixture.file.len() / 2]] {
            let id = upload(fixture, &[fixture.file, tail].concat()).await;
            receiver.first_try(&id, "job.completed").await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn runs_the_recipe_that_a_request_names() {
    if !is_image_tested() {
        return;
    }
    let recipes = format!(
        "{THUMBNAIL}\n[[recipe]]\nname = \"avatar\"\n\
         [[recipe.job]]\nname = \"square\"\nkind = \"convert\"\nformat = \"jpeg\"\n"
    );
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", recipes)
        .start()
        .await;
    let client = server.client();
    let mut request = TRANSPARENT_PNG.upload_request();
    request["recipe"] = json!("avatar");
    let id = client.upload(&request, TRANSPARENT_PNG.file).await;
    let ready = receiver.first_try(&id, "file.ready").await;
    let data = &ready.event["data"];
    assert_eq!(data["upload"]["recipe"], "avatar");
    assert_eq!(data["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(data["jobs"][0]["name"], "square");

    let mut request = TRANSPARENT_PNG.upload_request();
    request["recipe"] = json!("none");
    let id = client.upload(&request, TRANSPARENT_PNG.file).await;
    let read = client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    assert_eq!((&read["recipe"], &read["jobs"]), (&json!(null), &json!([])));

    request["recipe"] = json!("banner");
    let answer = client.create("unknown", &request).await;
    answer.expect_error(422, "unknown_recipe");
    let mut request = upload_request(b"hello");
    request["recipe"] = json!("avatar");
    let answer = client.create("not-applicable", &request).await;
    answer.expect_error(422, "recipe_not_applicable");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn separates_processing_from_the_api() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver).set("RECIPES", THUMBNAIL);
    let api = config.clone().set("ROLE", "api").start().await;
    let client = api.client();
    let request = TRANSPARENT_PNG.upload_request();
    let id = client.upload(&request, TRANSPARENT_PNG.file).await;
    let replaced_request = TRANSPARENT_PNG.upload_request();
    let replaced_id = client.upload(&replaced_request, TRANSPARENT_PNG.file).await;
    for id in [&id, &replaced_id] {
        let read = client.wait_until_delivered(id, &["upload.completed"]).await;
        assert_eq!(read["jobs"][0]["status"], "pending");
        assert_eq!(read["jobs"][0]["attempts"], 0);
    }
    // Processing must not use a file that was not verified.
    let other = FIXTURES[3].file;
    SEAWEEDFS
        .put(text(&replaced_request["key"]), "image/png", other)
        .await;

    let processing = config.set("ROLE", "processing").start().await;
    assert_eq!(processing.status("/health/live").await, Some(200));
    let unserved = processing.client().read(&id).await;
    unserved.expect_error(404, "not_found");
    let ready = receiver.first_try(&id, "file.ready").await;
    assert_eq!(ready.event["data"]["jobs"][0]["status"], "completed");
    let failed = receiver.first_try(&replaced_id, "job.failed").await;
    assert_eq!(failed.event["data"]["job"]["error"]["code"], "file_changed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finishes_the_job_of_a_node_that_was_killed() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver)
        .set(
            "RECIPES",
            THUMBNAIL.replace("webp", "avif").replace("50, 100", "8192"),
        )
        .set("LEASE_SECONDS", 2);
    let killed = config.clone().start().await;
    let file = noise(3000, 2000);
    let mut request = upload_request(&file);
    request["key"] = json!(unique_key("noise.png"));
    request["content_type"] = json!("image/png");
    let id = killed.client().upload(&request, &file).await;
    eventually("ffmpeg", async || {
        let search = "grep -qx ffmpeg /proc/[0-9]*/comm";
        let found = killed.run_in_container(&["sh", "-c", search]);
        found.status.success().then_some(())
    })
    .await;
    killed.kill();

    let server = config.start().await;
    let types = ["upload.completed", "job.completed", "file.ready"];
    let read = server.client().wait_until_delivered(&id, &types).await;
    assert_eq!(
        read["jobs"][0]["attempts"], 2,
        "the first one was interrupted"
    );
}

/// A PNG file that is slow to convert.
fn noise(width: u32, height: u32) -> Vec<u8> {
    let mut state = 1_u32;
    let pixels = RgbaImage::from_fn(width, height, |_, _| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [red, green, blue, _] = state.to_be_bytes();
        Rgba([red, green, blue, 255])
    });
    let mut file = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(pixels)
        .write_to(&mut file, ImageFormat::Png)
        .unwrap();
    file.into_inner()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn refuses_to_start_with_recipes_but_without_a_recent_ffmpeg() {
    if is_image_tested() {
        return; // It always has ffmpeg.
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver)
        .set("RECIPES", THUMBNAIL)
        .set_standard("PATH", "/missing");
    // A node that runs no jobs does not need it.
    config.clone().set("ROLE", "api").start().await.stop();

    // Programs that know only `-version`.
    let old = tempfile::tempdir().unwrap();
    for name in ["ffmpeg", "ffprobe"] {
        let program = old.path().join(name);
        fs::write(&program, "#!/bin/sh\ntest $# = 1").unwrap();
        fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
    }
    for path in ["/missing", old.path().to_str().unwrap()] {
        let output = config.clone().set_standard("PATH", path).run_to_exit();
        assert!(!output.status.success());
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(
            message.contains("the recipes need ffmpeg and ffprobe"),
            "{message}"
        );
    }
}
