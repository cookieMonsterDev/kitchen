//! Jobs that only find out what a file holds. They need the ffmpeg of the Docker image, so these
//! tests do nothing when the built binary is tested.

use futures_util::future::join_all;
use serde_json::json;

use crate::{
    fixtures::{
        EARLY_END, FASTER, Fixture, IMAGES, M4A_SOUND, SOUNDS, TILED_HEIC, TRANSPARENT_PNG, VIDEO,
        VIDEOS,
    },
    processing::{replace, with_codec, with_damaged_data},
    support::{
        Database, JOB_EVENTS, SEAWEEDFS, ServerConfig, WebhookReceiver, is_image_tested, text,
    },
};

const PROBE: &str = r#"
    [[recipe]]
    name = "inspect"
    match = ["image/*", "video/*", "audio/*"]

    [[recipe.job]]
    name = "media"
    kind = "probe"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finds_out_what_files_hold_and_stores_nothing() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", PROBE)
        .start()
        .await;
    let client = server.client();
    let recordings = VIDEOS.iter().chain([&EARLY_END]).chain(&SOUNDS);
    join_all(IMAGES.iter().chain(recordings).map(async |fixture| {
        let id = client.upload(&fixture.upload_request(), fixture.file).await;
        let read = client.wait_until_delivered(&id, &JOB_EVENTS).await;
        fixture.check_media(&read["file"]["media"]);
        let job = &read["jobs"][0];
        let expected = json!({
            "id": job["id"],
            "name": "media",
            "kind": "probe",
            "status": "completed",
            "attempts": 1,
            "outputs": [],
            "error": null,
            "finished_at": job["finished_at"],
        });
        assert_eq!(read["jobs"], json!([expected]), "{}", fixture.name);
        let ended = receiver.first_try(&id, "job.completed").await;
        assert_eq!(ended.event["data"]["job"], expected);
        assert_eq!(ended.event["data"]["file"], read["file"]);
        let key = text(&read["key"]);
        assert_eq!(SEAWEEDFS.keys(key).await, [key]);
    }))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finds_damaged_files() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", PROBE)
        .start()
        .await;
    let upload = async |fixture: &Fixture, file: &[u8]| {
        let request = fixture.upload_request_for(file);
        server.client().upload(&request, file).await
    };
    let tv = VIDEOS.iter().find(|fixture| fixture.name == "tv.mkv");
    let tv = tv.unwrap();
    let half = |fixture: &Fixture| fixture.file[..fixture.file.len() / 2].to_vec();
    let damaged = |format| format!("the file is damaged, or not in the {format} format");
    for (fixture, file, message) in [
        (&TRANSPARENT_PNG, half(&TRANSPARENT_PNG), damaged("PNG")),
        (&TILED_HEIC, half(&TILED_HEIC), damaged("HEIC")),
        (&M4A_SOUND, half(&M4A_SOUND), damaged("M4A")),
        // Their headers are right.
        (&VIDEO, with_damaged_data(VIDEO.file, 1), damaged("MP4")),
        (
            &M4A_SOUND,
            with_damaged_data(M4A_SOUND.file, 1),
            damaged("M4A"),
        ),
        (
            &VIDEO,
            with_codec(VIDEO.file, b"cvid"),
            "the video codec is cinepak, which is not supported in MP4 files".to_owned(),
        ),
        (
            tv,
            replace(tv.file, b"A_AAC", b"A_DTS"),
            "the audio codec is mp2, which is not supported in MKV files".to_owned(),
        ),
    ] {
        let id = upload(fixture, &file).await;
        let ready = receiver.first_try(&id, "file.ready").await;
        let job = &ready.event["data"]["jobs"][0];
        let error = json!({ "code": "invalid_file", "message": message });
        assert_eq!(job["error"], error, "{}", fixture.name);
        assert_eq!((&job["attempts"], &job["outputs"]), (&json!(1), &json!([])));
    }
    // One readable picture or sound is enough.
    for fixture in [&FASTER, &M4A_SOUND] {
        let id = upload(fixture, &with_damaged_data(fixture.file, 4)).await;
        receiver.first_try(&id, "job.completed").await;
    }
}

/// `processing.rs` tests the limits for videos, which other jobs have too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn an_image_and_a_recording_have_limits_of_their_own() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", PROBE)
        .set("MAX_IMAGE_PIXELS", 76_799)
        .set("MAX_VIDEO_SECONDS", 2)
        .start()
        .await;
    let too_long = "the file plays for 2.5 seconds, more than the allowed 2";
    for (fixture, message) in [
        (
            TRANSPARENT_PNG,
            "the image has 320x240 pixels, more than the allowed 76799",
        ),
        (M4A_SOUND, too_long),
        // It has as many pixels as the image.
        (VIDEO, too_long),
    ] {
        let request = fixture.upload_request();
        let id = server.client().upload(&request, fixture.file).await;
        let failed = receiver.first_try(&id, "job.failed").await;
        let job = &failed.event["data"]["job"];
        let error = json!({ "code": "limit_exceeded", "message": message });
        assert_eq!(job["error"], error, "{}", fixture.name);
        assert_eq!(job["attempts"], 1);
    }
}
