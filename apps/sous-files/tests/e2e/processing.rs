//! Recipes, jobs and their failures. Most of these tests need the ffmpeg of the Docker image,
//! and do nothing when the built binary is tested.

use std::{
    fs::{self, Permissions},
    io::Cursor,
    os::unix::fs::PermissionsExt,
    time::Duration,
};

use image::{GrayImage, ImageFormat, Rgba, RgbaImage};
use serde_json::json;

use crate::{
    fixtures::{
        FASTER, Fixture, IMAGES, M4A_SOUND, PORTRAIT_VIDEO, TILED_HEIC, TRANSPARENT_PNG,
        TRANSPARENT_WEBP, TURNED_JPEG, VIDEO, VIDEOS,
    },
    support::{
        AZURITE, COMPLETION_EVENTS, Database, GARAGE, JOB_EVENTS, SEAWEEDFS, ServerConfig,
        WebhookReceiver, is_image_tested, send_file, text, upload_request,
    },
};

/// Makes a small WebP image of every picture.
pub const THUMBNAIL: &str = r#"
    [[recipe]]
    name = "photo"
    match = ["image/*"]

    [[recipe.job]]
    name = "small"
    kind = "thumbnail"
    format = "webp"
    sizes = [50, 100]
"#;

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

    let read = client.wait_until_delivered(id, &JOB_EVENTS).await;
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

    let [completed, ended, ready] = JOB_EVENTS.map(async |kind| receiver.first_try(id, kind).await);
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
async fn processes_a_file_sent_to_azure_in_parts() {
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
    request["bucket"] = json!(AZURITE.alias);
    request["multipart"] = json!(true);
    let created = client.create_new(&request).await;
    let (id, key) = (text(&created["id"]), text(&created["key"]));
    let part = &created["multipart"]["parts"][0];
    AZURITE.send_part(key, part, TRANSPARENT_PNG.file).await;
    client.check(id).await.expect(202);

    let read = client.wait_until_delivered(id, &JOB_EVENTS).await;
    let outputs = read["jobs"][0]["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 2);
    for output in outputs {
        let (content_type, file) = AZURITE.get(text(&output["key"])).await;
        assert_eq!(content_type, "image/webp");
        assert_eq!(output["size"], file.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn processes_a_file_that_arrives_after_its_upload_has_expired() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", THUMBNAIL)
        .set("UPLOAD_URL_LIFETIME_SECONDS", 1)
        .set("UPLOAD_GRACE_SECONDS", 1)
        .set("FIRST_CHECK_SECONDS", 1)
        .start()
        .await;
    let client = server.client();
    let created = client.create_new(&TRANSPARENT_PNG.upload_request()).await;
    let (id, key) = (text(&created["id"]), text(&created["key"]));
    receiver.first_try(id, "upload.expired").await;

    SEAWEEDFS.put(key, "image/png", TRANSPARENT_PNG.file).await;
    client.check(id).await.expect(202);
    let [completed, ended, ready] = JOB_EVENTS;
    let types = ["upload.expired", completed, ended, ready];
    let read = client.wait_until_delivered(id, &types).await;
    assert_eq!(read["status"], "completed");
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
        let request = fixture.upload_request_for(file);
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
    for fixture in [&TRANSPARENT_PNG, &TURNED_JPEG] {
        for tail in [b"\n".as_slice(), &fixture.file[..fixture.file.len() / 2]] {
            let id = upload(fixture, &[fixture.file, tail].concat()).await;
            receiver.first_try(&id, "job.completed").await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn names_the_reason_why_a_video_has_no_thumbnail() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", THUMBNAIL.replace("image/*", "video/*"))
        .start()
        .await;
    for (file, code, message) in [
        (
            with_codec(VIDEO.file, b"cvid"),
            "invalid_file",
            "the video codec is cinepak, which is not supported in MP4 files",
        ),
        // ffmpeg could decode this one, but must not in an MP4 file.
        (
            with_codec(VIDEO.file, b"vp08"),
            "invalid_file",
            "the video codec is vp8, which is not supported in MP4 files",
        ),
        (
            with_damaged_data(VIDEO.file, 1),
            "invalid_file",
            "the file is damaged, or not in the MP4 format",
        ),
        (
            M4A_SOUND.file.to_vec(),
            "missing_track",
            "the file has no picture",
        ),
    ] {
        let request = VIDEO.upload_request_for(&file);
        let id = server.client().upload(&request, &file).await;
        let failed = receiver.first_try(&id, "job.failed").await;
        let job = &failed.event["data"]["job"];
        assert_eq!(job["error"], json!({ "code": code, "message": message }));
        assert_eq!(job["attempts"], 1);
    }
    // Only the start of this one is unreadable.
    let file = with_damaged_data(FASTER.file, 4);
    let request = FASTER.upload_request_for(&file);
    let id = server.client().upload(&request, &file).await;
    receiver.first_try(&id, "job.completed").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn converts_no_video_beyond_the_limits() {
    if !is_image_tested() {
        return;
    }
    let recipes = r#"
        [[recipe]]
        name = "film"
        match = ["video/*"]

        [[recipe.job]]
        name = "poster"
        kind = "thumbnail"
        format = "jpeg"
        sizes = [100]

        [[recipe.job]]
        name = "sound"
        kind = "convert"
        format = "mp3"

        [[recipe.job]]
        name = "media"
        kind = "probe"
    "#;
    for (variable, limit, fixture, message) in [
        (
            "MAX_VIDEO_SECONDS",
            10,
            PORTRAIT_VIDEO,
            "the file plays for 13.0 seconds, more than the allowed 10",
        ),
        (
            "MAX_VIDEO_FRAME_RATE",
            20,
            VIDEO,
            "the video has 30.0 frames per second, more than the allowed 20",
        ),
        (
            "MAX_VIDEO_PIXELS",
            76_799,
            VIDEO,
            "the video has 320x240 pixels, more than the allowed 76799",
        ),
    ] {
        let database = Database::new();
        let receiver = WebhookReceiver::start().await;
        let server = ServerConfig::new(&database, &receiver)
            .set("RECIPES", recipes)
            .set(variable, limit)
            .start()
            .await;
        let request = fixture.upload_request();
        let id = server.client().upload(&request, fixture.file).await;
        let ready = receiver.first_try(&id, "file.ready").await;
        let jobs = &ready.event["data"]["jobs"];
        assert_eq!(jobs[0]["status"], "completed", "a poster has no such limit");
        let error = json!({ "code": "limit_exceeded", "message": message });
        for job in [&jobs[1], &jobs[2]] {
            assert_eq!(job["error"], error, "{}", job["name"]);
            assert_eq!(job["attempts"], 1);
        }
    }
}

fn black_png(width: u32, height: u32) -> Vec<u8> {
    let mut file = Cursor::new(Vec::new());
    GrayImage::new(width, height)
        .write_to(&mut file, ImageFormat::Png)
        .unwrap();
    file.into_inner()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn calls_no_file_damaged_because_of_its_size() {
    if !is_image_tested() {
        return;
    }
    let film = r#"
        [[recipe]]
        name = "film"
        match = ["video/*"]

        [[recipe.job]]
        name = "poster"
        kind = "thumbnail"
        format = "jpeg"
        sizes = [100]

        [[recipe.job]]
        name = "video"
        kind = "convert"
        format = "mp4"

        [[recipe.job]]
        name = "stream"
        kind = "hls"
        resolutions = [180]
    "#;
    // ffmpeg rounds this width up before it compares the pixels with its limit.
    let (width, height) = (180, 320);
    let limit = width * height;
    let within = Fixture {
        name: "black.png",
        file: black_png(width, height).leak(),
        size: Some((width, height)),
        ..TRANSPARENT_PNG
    };
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", format!("{THUMBNAIL}{film}"))
        .set("MAX_IMAGE_PIXELS", limit)
        .set("MAX_VIDEO_PIXELS", limit)
        .start()
        .await;
    for fixture in [&within].into_iter().chain(&IMAGES).chain(&VIDEOS) {
        let request = fixture.upload_request();
        let id = server.client().upload(&request, fixture.file).await;
        let ready = receiver.first_try(&id, "file.ready").await;
        let (width, height) = fixture.size.unwrap();
        for job in ready.event["data"]["jobs"].as_array().unwrap() {
            let name = format!("{} of {}", job["name"], fixture.name);
            if width * height <= limit {
                assert_eq!(job["status"], "completed", "{name}: {}", job["error"]);
                continue;
            }
            assert_eq!(job["error"]["code"], "limit_exceeded", "{name}");
            let message = text(&job["error"]["message"]);
            let reason = format!(" pixels, more than the allowed {limit}");
            assert!(message.ends_with(&reason), "{name}: {message}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn makes_a_large_avif_image_of_a_transparent_screenshot() {
    if !is_image_tested() {
        return;
    }
    let recipe = r#"
        [[recipe]]
        name = "photo"
        match = ["image/*"]

        [[recipe.job]]
        name = "large"
        kind = "thumbnail"
        format = "avif"
        sizes = [8192]
    "#;
    let database = Database::new();
    let mut receiver = WebhookReceiver::start().await;
    // The time that ffmpeg has by default.
    receiver.patience = Duration::from_secs(120);
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", recipe)
        .start()
        .await;

    // libaom takes few colors and many edges for a screenshot, and would look for repeated parts.
    // It would do so twice, because an AVIF file has the transparency as a second picture. The
    // picture is as wide as its thumbnail, because a change of size would blur the edges.
    let squares = RgbaImage::from_fn(1024, 762, |x, y| match (x + y) % 2 {
        0 => Rgba([20, 30, 60, 255]),
        _ => Rgba([240, 240, 230, 128]),
    });
    let mut file = Cursor::new(Vec::new());
    squares.write_to(&mut file, ImageFormat::Png).unwrap();
    // ffmpeg tells the format of a picture from the name of its file.
    let enlarge = "cat > /tmp/squares.png && ffmpeg -v error -i /tmp/squares.png -sws_flags neighbor \
        -vf scale=8192:6096,format=rgba64be -c:v png -f image2 -update 1 pipe:1";
    let file = server.pipe_through(&["sh", "-c", enlarge], file.get_ref());

    let request = TRANSPARENT_PNG.upload_request_for(&file);
    let id = server.client().upload(&request, &file).await;
    let ready = receiver.first_try(&id, "file.ready").await;
    let job = &ready.event["data"]["jobs"][0];
    assert_eq!(job["status"], "completed", "{}", job["error"]);
    assert_eq!(job["attempts"], 1);
    let output = &job["outputs"][0];
    assert_eq!(
        (&output["width"], &output["height"]),
        (&json!(8192), &json!(6096))
    );
}

/// Makes an MP4 file with H.264 claim another codec.
pub fn with_codec(file: &[u8], codec: &[u8; 4]) -> Vec<u8> {
    replace(file, b"avc1", codec)
}

/// Makes the first part of the pictures and sounds in an MP4 file unreadable, such as a quarter
/// for 4.
pub fn with_damaged_data(file: &[u8], part: usize) -> Vec<u8> {
    let mut file = file.to_vec();
    let name = file.windows(4).position(|bytes| bytes == b"mdat").unwrap();
    let size = u32::from_be_bytes(file[name - 4..name].try_into().unwrap()) as usize;
    file[name + 4..][..(size - 8) / part].fill(0xff);
    file
}

/// Replaces some bytes everywhere in a file by others of the same length.
pub fn replace(file: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut file = file.to_vec();
    while let Some(start) = file.windows(old.len()).position(|bytes| bytes == old) {
        file[start..start + old.len()].copy_from_slice(new);
    }
    file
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
    let other = TRANSPARENT_WEBP.file;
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
