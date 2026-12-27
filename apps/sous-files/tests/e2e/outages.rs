//! Nodes that crash, and a database, bucket or webhook endpoint that does not work. No upload
//! may be lost or stuck.

use std::{collections::BTreeSet, io::Cursor, time::Duration};

use futures_util::future::join_all;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde_json::json;
use sqlx::Connection;
use tokio::time::sleep;

use crate::support::{
    COMPLETION_EVENTS, Client, Database, Gate, JOB_EVENTS, SEAWEEDFS, Server, ServerConfig,
    WebhookReceiver, eventually, is_image_tested, unique_key, upload_request,
};

const FILE: &[u8] = b"hello";

/// How long after its creation a scheduled check looks for a file in the tests in which nobody
/// asks for one after the outage.
const FIRST_CHECK: Duration = Duration::from_secs(2);

/// Longer than a node needs to notice that a check or a lease of 2 seconds is due.
const UNTIL_DUE: Duration = Duration::from_secs(3);

/// Takes a second or more for the image of [`noise`].
pub const SLOW_THUMBNAIL: &str = r#"
    [[recipe]]
    name = "photo"
    match = ["image/*"]

    [[recipe.job]]
    name = "large"
    kind = "thumbnail"
    format = "avif"
    sizes = [8192]
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finishes_checks_after_the_bucket_was_unavailable() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let gate = seaweedfs_gate().await;
    let server = ServerConfig::new(&database, &receiver)
        .bucket_behind(&gate, &SEAWEEDFS)
        .start()
        .await;
    let client = server.client();
    let id = send_unchecked(&client).await;
    gate.close();
    client.check(&id).await.expect(202);
    let later = upload_request(FILE);
    let refused = client.create("later", &later).await;
    refused.expect_error(503, "unavailable");
    // By now, the check has failed more than once.
    sleep(Duration::from_secs(2)).await;
    assert_eq!(client.read(&id).await.expect(200)["status"], "pending");

    gate.open();
    let read = client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    assert_eq!(read["status"], "completed");
    client.create("later", &later).await.expect(201);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finishes_a_job_after_the_bucket_was_unavailable() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let gate = seaweedfs_gate().await;
    let server = ServerConfig::new(&database, &receiver)
        .bucket_behind(&gate, &SEAWEEDFS)
        .set("RECIPES", SLOW_THUMBNAIL)
        .start()
        .await;
    let client = server.client();
    let id = upload_noise(&client).await;
    wait_for_ffmpeg(&server).await;
    gate.close();
    wait_for_end_of_ffmpeg(&server).await;
    // The output cannot be stored now.
    sleep(Duration::from_secs(1)).await;
    let job = client.read(&id).await.expect(200)["jobs"][0].clone();
    assert_eq!(job["status"], "pending");

    gate.open();
    let read = client.wait_until_delivered(&id, &JOB_EVENTS).await;
    let attempts = &read["jobs"][0]["attempts"];
    assert_eq!(attempts, 1, "the outage counts as an attempt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn delivers_events_after_the_webhook_endpoint_was_unavailable() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let gate = Gate::to(&receiver.url).await;
    let server = ServerConfig::new(&database, &receiver)
        .set("WEBHOOK_URL", format!("{}/webhooks", gate.url))
        .start()
        .await;
    gate.close();
    let client = server.client();
    let id = client.upload(&upload_request(FILE), FILE).await;
    let read = client.wait_until_refused(&id).await;
    assert_eq!(read["status"], "completed");

    gate.open();
    client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    assert_eq!(receiver.received().len(), COMPLETION_EVENTS.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn goes_on_after_the_database_was_locked() {
    if is_image_tested() {
        return; // Its files are out of reach, and the program is the same.
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("FIRST_CHECK_SECONDS", FIRST_CHECK.as_secs())
        .start()
        .await;
    let client = server.client();
    let id = &send_unchecked(&client).await;

    let lock = database.lock().await;
    let later = upload_request(FILE);
    let (refused, unchecked) = tokio::join!(client.create("later", &later), client.check(id));
    refused.expect_error(503, "unavailable");
    unchecked.expect_error(503, "unavailable");
    sleep(UNTIL_DUE).await;
    assert_eq!(client.read(id).await.expect(200)["status"], "pending");
    assert_eq!(server.status("/health/ready").await, Some(200));

    lock.close().await.unwrap();
    client.create("later", &later).await.expect(201);
    client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    // All workers together, although each has failed.
    assert_eq!(server.output().matches("cannot take work").count(), 1);
}

/// Otherwise nobody could see why it is not ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn says_once_that_its_start_waits_for_the_database() {
    const WARNING: &str = "waiting to open the database, because another node is writing to it";
    let database = Database::new();
    if matches!(database, Database::Volume(_)) {
        return; // Its files are out of reach, and the program is the same.
    }
    let receiver = WebhookReceiver::start().await;
    // It creates the file that the test locks.
    Server::start(&database, &receiver).await.stop();

    let lock = database.lock().await;
    let mut server = ServerConfig::new(&database, &receiver).spawn();
    server.wait_until_logged(WARNING).await;
    // Longer than the next attempt to get the lock.
    sleep(Duration::from_secs(6)).await;
    assert_ne!(server.status("/health/ready").await, Some(200));
    lock.close().await.unwrap();
    server.wait_until_ready().await;
    assert_eq!(server.output().matches(WARNING).count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn goes_on_after_the_database_was_unavailable() {
    let database = Database::new();
    let Some((gate, url)) = database.gate().await else {
        return; // SQLite is part of the server.
    };
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("DATABASE_URL", url)
        .set("FIRST_CHECK_SECONDS", FIRST_CHECK.as_secs())
        .start()
        .await;
    let client = server.client();
    let id = &send_unchecked(&client).await;

    gate.close();
    let later = upload_request(FILE);
    let refused = client.create("later", &later).await;
    refused.expect_error(503, "unavailable");
    assert_eq!(server.status("/health/ready").await, Some(503));
    assert_eq!(server.status("/health/live").await, Some(200));
    sleep(UNTIL_DUE).await;

    gate.open();
    client.create("later", &later).await.expect(201);
    client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    assert_eq!(server.status("/health/ready").await, Some(200));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn goes_on_after_the_disk_of_the_database_was_full() {
    if !is_image_tested() {
        return;
    }
    let database = Database::on_small_disk(8);
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("FIRST_CHECK_SECONDS", FIRST_CHECK.as_secs())
        .start()
        .await;
    let client = server.client();
    let id = &send_unchecked(&client).await;

    // Ends with an error when the disk is full.
    server.run_in_container(&["sh", "-c", "cat /dev/zero > /data/other"]);
    let later = upload_request(FILE);
    let refused = eventually("a full disk", async || {
        let answer = client.create("later", &later).await;
        (answer.status() != 200 && answer.status() != 201).then_some(answer)
    });
    refused.await.expect_error(503, "unavailable");
    sleep(UNTIL_DUE).await;
    assert_eq!(client.read(id).await.expect(200)["status"], "pending");

    let freed = server.run_in_container(&["rm", "/data/other"]);
    assert!(freed.status.success());
    client.create("later", &later).await.expect(201);
    client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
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
        .set("RECIPES", SLOW_THUMBNAIL)
        .set("LEASE_SECONDS", 2);
    let killed = config.clone().start().await;
    let id = upload_noise(&killed.client()).await;
    wait_for_ffmpeg(&killed).await;
    killed.kill();

    let server = config.start().await;
    let client = server.client();
    let read = client.wait_until_delivered(&id, &JOB_EVENTS).await;
    let attempts = &read["jobs"][0]["attempts"];
    assert_eq!(attempts, 2, "the first one was interrupted");
}

/// Kills a node while everything it needs fails, and the next one while it still cannot deliver
/// events.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn loses_no_upload_when_everything_fails_at_once() {
    const UPLOADS: usize = 40;
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let bucket_gate = seaweedfs_gate().await;
    let webhook_gate = Gate::to(&receiver.url).await;
    let config = ServerConfig::new(&database, &receiver)
        .bucket_behind(&bucket_gate, &SEAWEEDFS)
        .set("WEBHOOK_URL", format!("{}/webhooks", webhook_gate.url))
        .set("LEASE_SECONDS", 2);
    let first = config.clone().start().await;
    let second = config.clone().start().await;
    let client = first.client();
    let ids = join_all((0..UPLOADS).map(|_| send_unchecked(&client))).await;
    bucket_gate.close();
    webhook_gate.close();
    join_all(
        ids.iter()
            .map(async |id| client.check(id).await.expect(202)),
    )
    .await;
    first.kill();
    sleep(UNTIL_DUE).await;
    let client = second.client();
    for id in &ids {
        assert_eq!(client.read(id).await.expect(200)["status"], "pending");
    }

    bucket_gate.open();
    client
        .wait_until(&ids[0], |upload| upload["status"] == "completed")
        .await;
    second.kill();

    let last = config.start().await;
    assert!(receiver.received().is_empty());
    webhook_gate.open();
    let client = last.client();
    let waits = ids.iter().map(async |id| {
        let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
        assert_eq!(read["status"], "completed");
    });
    join_all(waits).await;
    let received = receiver.received();
    let event_ids: BTreeSet<_> = received.iter().map(|event| &event.event_id).collect();
    assert_eq!(event_ids.len(), COMPLETION_EVENTS.len() * UPLOADS);
}

async fn send_unchecked(client: &Client) -> String {
    client.upload_unreported(&upload_request(FILE), FILE).await
}

pub async fn seaweedfs_gate() -> Gate {
    Gate::to(SEAWEEDFS.public_endpoint).await
}

/// Uploads a PNG file that is slow to convert.
pub async fn upload_noise(client: &Client) -> String {
    let file = noise(3000, 2000);
    let mut request = upload_request(&file);
    request["key"] = json!(unique_key("noise.png"));
    request["content_type"] = json!("image/png");
    client.upload(&request, &file).await
}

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

pub async fn wait_for_ffmpeg(server: &Server) {
    let is_running = async || runs_ffmpeg(server).then_some(());
    eventually("ffmpeg", is_running).await;
}

pub async fn wait_for_end_of_ffmpeg(server: &Server) {
    let has_ended = async || (!runs_ffmpeg(server)).then_some(());
    eventually("the end of ffmpeg", has_ended).await;
}

fn runs_ffmpeg(server: &Server) -> bool {
    let search = "grep -qx ffmpeg /proc/[0-9]*/comm";
    let found = server.run_in_container(&["sh", "-c", search]);
    found.status.success()
}
