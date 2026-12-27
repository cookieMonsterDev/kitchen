//! Uploads that the API cancels or deletes.

use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    fixtures::PORTRAIT_VIDEO,
    multipart::{multipart_id, multipart_request, parts_of},
    outages::{
        SLOW_THUMBNAIL, seaweedfs_gate, upload_noise, wait_for_end_of_ffmpeg, wait_for_ffmpeg,
    },
    support::{
        AZURITE, Bucket, COMPLETION_EVENTS, Database, GARAGE, SEAWEEDFS, ServerConfig,
        WebhookReceiver, is_image_tested, send_file, start_server, text, upload_request,
    },
};

const FILE: &[u8] = b"hello";

const DELETION_EVENTS: [&str; 3] = ["upload.completed", "file.ready", "upload.deleted"];

fn request_to(bucket: &Bucket) -> Value {
    let mut upload = upload_request(FILE);
    upload["bucket"] = json!(bucket.alias);
    upload
}

async fn assert_absent(bucket: &Bucket, keys: &[String]) {
    let heads = join_all(keys.iter().map(|key| bucket.head(key))).await;
    for (key, head) in keys.iter().zip(heads) {
        assert!(head.is_none(), "{key} is still in {}", bucket.alias);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn cancels_a_waiting_upload() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let buckets = [&SEAWEEDFS, &GARAGE, &AZURITE];
    let aliases = buckets.map(|bucket| bucket.alias);
    let server = ServerConfig::new(&database, &receiver)
        .api_key("limited", &aliases, "max_waiting_uploads = 1")
        .start()
        .await;
    let client = server.client_of("limited");
    for bucket in buckets {
        // The next one is accepted only because this one no longer waits.
        let id = client.upload_unreported(&request_to(bucket), FILE).await;
        let cancelled = client.delete(&id).await.expect(202);
        assert_eq!(cancelled["status"], "rejected");
        assert_eq!(cancelled["rejection"]["code"], "cancelled");
        client.wait_until_deleted(&id).await;
        assert_absent(bucket, &[text(&cancelled["key"]).to_owned()]).await;

        client.check(&id).await.expect(202);
        let read = client.wait_until_delivered(&id, &["upload.rejected"]).await;
        assert_eq!(read["status"], "rejected");
        let event = receiver.first_try(&id, "upload.rejected").await.event;
        assert_eq!(event["data"]["rejection"], cancelled["rejection"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn aborts_the_multipart_upload_of_a_cancelled_upload() {
    let (_database, _receiver, server) = start_server().await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE, &AZURITE] {
        let created = client
            .create_new(&multipart_request(bucket, FILE.len() as u64))
            .await;
        let (id, key) = (text(&created["id"]), text(&created["key"]));
        let part = &parts_of(&created)[0];
        bucket.send_part(key, part, FILE).await;
        client.delete(id).await.expect(202);
        client.wait_until_deleted(id).await;

        // Azure deletes the parts itself after a week.
        if bucket.alias != AZURITE.alias {
            let parts = bucket.parts(key, multipart_id(&created)).await;
            assert!(parts.is_none(), "{}", bucket.alias);
            assert_eq!(send_file(part, FILE).await, 404);
        }
        client.check(id).await.expect(202);
        client.wait_until_delivered(id, &["upload.rejected"]).await;
        assert_absent(bucket, &[key.to_owned()]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn deletes_a_completed_file_with_everything_under_its_outputs() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .api_key("other", &[SEAWEEDFS.alias], "")
        .start()
        .await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE, &AZURITE] {
        let request = request_to(bucket);
        let id = client.upload(&request, FILE).await;
        client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
        let key = text(&request["key"]);
        // As a failed job or an older recipe leaves them behind.
        let names = ["old/320.webp", "stream/720_00000.m4s", "é &+%.txt"];
        let mut deleted: Vec<_> = names
            .map(|name| format!("{key}.outputs/{name}"))
            .into_iter()
            .collect();
        let neighbour = format!("{key}.outputs-1/320.webp");
        for key in deleted.iter().chain([&neighbour]) {
            bucket.put(key, "image/webp", FILE).await;
        }
        deleted.push(key.to_owned());

        let foreign = server.client_of("other").delete(&id).await;
        foreign.expect_error(404, "not_found");
        let answer = client.delete(&id).await.expect(202);
        assert_eq!(answer["status"], "completed");
        let read = client.wait_until_delivered(&id, &DELETION_EVENTS).await;
        assert_eq!(read["status"], "completed");
        assert_eq!(read["deleted_at"], answer["deleted_at"]);
        assert_absent(bucket, &deleted).await;
        assert!(bucket.head(&neighbour).await.is_some());
        bucket.delete(&neighbour).await;

        let repeated = client.delete(&id).await.expect(200);
        assert_eq!(repeated["deleted_at"], answer["deleted_at"]);
        let event = receiver.first_try(&id, "upload.deleted").await.event;
        assert_eq!(event["data"]["upload"]["key"], request["key"]);
        assert_eq!(event["data"]["file"], read["file"]);
        // A key never stands for two files.
        let taken = client.create("second", &request).await;
        taken.expect_error(409, "key_taken");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn deletes_a_video_with_its_stream_and_poster() {
    const RECIPE: &str = r#"
        [[recipe]]
        name = "video"
        match = ["video/*"]

        [[recipe.job]]
        name = "poster"
        kind = "thumbnail"
        format = "webp"
        sizes = [100]

        [[recipe.job]]
        name = "stream"
        kind = "hls"
        resolutions = [144]
    "#;
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", RECIPE)
        .start()
        .await;
    let client = server.client();
    let request = PORTRAIT_VIDEO.upload_request();
    let id = client.upload(&request, PORTRAIT_VIDEO.file).await;
    let is_ready = |upload: &Value| {
        let events = upload["events"].as_array().unwrap();
        events.iter().any(|event| event["type"] == "file.ready")
    };
    let read = client.wait_until(&id, is_ready).await;
    let jobs = read["jobs"].as_array().unwrap();
    let outputs = jobs
        .iter()
        .flat_map(|job| job["outputs"].as_array().unwrap());
    let mut keys: Vec<_> = outputs
        .map(|output| text(&output["key"]).to_owned())
        .collect();
    assert_eq!(keys.len(), 3, "a poster and two playlists: {jobs:#?}");
    let folder = format!("{}.outputs/stream", text(&request["key"]));
    keys.extend(["144_init.mp4", "144_00000.m4s"].map(|name| format!("{folder}/{name}")));
    for key in &keys {
        assert!(SEAWEEDFS.head(key).await.is_some(), "{key}");
    }
    keys.push(text(&request["key"]).to_owned());

    client.delete(&id).await.expect(202);
    client.wait_until_deleted(&id).await;
    assert_absent(&SEAWEEDFS, &keys).await;
    receiver.first_try(&id, "upload.deleted").await;
    let retried = client.retry_job(text(&jobs[0]["id"])).await;
    retried.expect_error(409, "upload_deleted");
}

/// The request reaches another node than the one that runs the job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn a_running_job_leaves_no_outputs_behind() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver)
        .set("RECIPES", SLOW_THUMBNAIL)
        .set("LEASE_SECONDS", 2);
    let node = config.clone().start().await;
    let id = upload_noise(&node.client()).await;
    wait_for_ffmpeg(&node).await;
    let other = config.set("ROLE", "api").start().await;
    let client = other.client();
    let deleted = client.delete(&id).await.expect(202);
    let read = client
        .wait_until_delivered(&id, &["upload.completed", "upload.deleted"])
        .await;
    assert_eq!(read["jobs"][0]["status"], "failed");
    assert_eq!(read["jobs"][0]["error"]["code"], "upload_deleted");

    wait_for_end_of_ffmpeg(&node).await;
    sleep(Duration::from_secs(1)).await;
    let key = text(&deleted["key"]).to_owned();
    let output = format!("{key}.outputs/large/8192.avif");
    assert_absent(&SEAWEEDFS, &[key, output]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finishes_a_deletion_after_the_bucket_was_unavailable() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let gate = seaweedfs_gate().await;
    let server = ServerConfig::new(&database, &receiver)
        .bucket_behind(&gate, &SEAWEEDFS)
        .start()
        .await;
    let client = server.client();
    let request = upload_request(FILE);
    let id = client.upload(&request, FILE).await;
    client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    gate.close();
    client.delete(&id).await.expect(202);
    // By now, the deletion has failed more than once.
    sleep(Duration::from_secs(2)).await;
    client.delete(&id).await.expect(202);
    let key = text(&request["key"]).to_owned();
    assert!(SEAWEEDFS.head(&key).await.is_some());

    gate.open();
    client.wait_until_delivered(&id, &DELETION_EVENTS).await;
    assert_absent(&SEAWEEDFS, &[key]).await;
}
