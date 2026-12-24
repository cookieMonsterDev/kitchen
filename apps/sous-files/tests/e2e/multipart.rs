//! Files that clients send in parts.

use serde_json::{Value, json};

use crate::support::{
    AZURITE, Bucket, COMPLETION_EVENTS, Database, GARAGE, SEAWEEDFS, Server, ServerConfig,
    WebhookReceiver, eventually, send_file, sha256_base64, text, upload_request,
};

const FILE: &[u8] = b"hello";

/// Of every part but the last, as long as the file is not very large.
const PART_BYTES: usize = 16 * 1024 * 1024;

/// A request to upload a file of `size` bytes in parts.
fn multipart_request(bucket: &Bucket, size: u64) -> Value {
    let mut upload = upload_request(FILE);
    upload["bucket"] = json!(bucket.alias);
    upload["size"] = json!(size);
    upload["multipart"] = json!(true);
    upload
}

fn parts_of(created: &Value) -> &[Value] {
    assert_eq!(created.get("request"), None);
    created["multipart"]["parts"].as_array().unwrap()
}

/// The provider's ID of the multipart upload, still encoded for a URL.
fn multipart_id(created: &Value) -> &str {
    let url = text(&parts_of(created)[0]["url"]);
    let (_, rest) = url.split_once("&uploadId=").unwrap();
    rest.split('&').next().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_a_file_of_three_parts_at_seaweedfs() {
    completes_a_file_of_three_parts(&SEAWEEDFS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_a_file_of_three_parts_at_garage() {
    completes_a_file_of_three_parts(&GARAGE).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_a_file_of_three_parts_at_azure() {
    completes_a_file_of_three_parts(&AZURITE).await;
}

/// The only test that sends whole parts.
async fn completes_a_file_of_three_parts(bucket: &Bucket) {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let mut file = vec![b'a'; PART_BYTES];
    file.resize(2 * PART_BYTES, b'b');
    file.push(b'c');
    let is_azure = bucket.alias == AZURITE.alias;
    let upload = multipart_request(bucket, file.len() as u64);
    let created = client.create("request-1", &upload).await.expect(201);
    let repeated = client.create("request-1", &upload).await.expect(200);
    assert_eq!(repeated, created);
    let (id, key) = (text(&created["id"]), text(&created["key"]));
    assert_eq!(created["multipart"]["part_size"], PART_BYTES);
    let parts = parts_of(&created);
    assert_eq!(parts.len(), 3);
    for part in parts {
        assert_eq!(part["method"], "PUT");
        assert_eq!(part["headers"], json!({}));
        let url_start = format!("{}?", bucket.url(key));
        assert!(text(&part["url"]).starts_with(&url_start));
    }

    let slices: Vec<_> = file.chunks(PART_BYTES).collect();
    if !is_azure {
        let status = send_file(&parts[2], b"cc").await;
        assert_eq!(status, 403, "another size");
    }
    for index in [2, 0] {
        bucket.send_part(key, &parts[index], slices[index]).await;
    }
    // Too early, which does no harm.
    client.check(id).await.expect(202);
    for index in [0, 1] {
        bucket.send_part(key, &parts[index], slices[index]).await;
    }
    client.check(id).await.expect(202);

    let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    assert_eq!(read["status"], "completed");
    assert_eq!(read.get("multipart"), None);
    let expected = json!({
        "size": file.len(),
        "content_type": "text/plain",
        "checksum_sha256": null,
        "version": { "etag": bucket.etag(key).await, "version_id": null },
        "media": null,
    });
    assert_eq!(read["file"], expected);
    let (content_type, stored) = bucket.get(key).await;
    assert_eq!(content_type, "text/plain");
    assert!(stored == file, "the parts are joined in order");
    if !is_azure {
        assert_eq!(send_file(&parts[2], slices[2]).await, 404, "a late part");
    }
    bucket.delete(key).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn compares_the_file_with_a_promised_checksum() {
    const SAME_SIZE: &[u8] = b"hullo";
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE, &AZURITE] {
        for file in [FILE, SAME_SIZE] {
            let mut upload = multipart_request(bucket, FILE.len() as u64);
            upload["checksum_sha256"] = json!(sha256_base64(FILE));
            let created = client.create_new(&upload).await;
            let (id, key) = (text(&created["id"]), text(&created["key"]));
            bucket.send_part(key, &parts_of(&created)[0], file).await;
            client.check(id).await.expect(202);
            let read = client.wait_until(id, |upload| upload["status"] != "pending");
            let read = read.await;
            if file == FILE {
                let checksum = &read["file"]["checksum_sha256"];
                assert_eq!(*checksum, upload["checksum_sha256"]);
            } else {
                assert_eq!(read["rejection"]["code"], "checksum_mismatch");
                eventually("the deletion of the file", async || {
                    bucket.head(key).await.is_none().then_some(())
                })
                .await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn deletes_the_parts_of_an_expired_upload() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("UPLOAD_URL_LIFETIME_SECONDS", 2)
        .set("UPLOAD_GRACE_SECONDS", 1)
        .set("FIRST_CHECK_SECONDS", 1)
        .start()
        .await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE] {
        let upload = multipart_request(bucket, 2 * PART_BYTES as u64 + 1);
        let created = client.create_new(&upload).await;
        let (id, key) = (text(&created["id"]), text(&created["key"]));
        assert_eq!(send_file(&parts_of(&created)[2], b"c").await, 200);
        client.check(id).await.expect(202);
        let parts = bucket.parts(key, multipart_id(&created)).await.unwrap();
        let numbers: Vec<_> = parts.iter().map(|part| part.number.as_str()).collect();
        assert_eq!(numbers, ["3"]);

        receiver.first_try(id, "upload.expired").await;
        let parts = bucket.parts(key, multipart_id(&created)).await;
        assert!(parts.is_none(), "{}", bucket.alias);
        assert!(bucket.head(key).await.is_none());
    }
}

/// Azure keeps the parts of the first upload, but they never get into the file of the second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn never_joins_the_parts_of_an_expired_upload_at_azure() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("UPLOAD_URL_LIFETIME_SECONDS", 2)
        .set("UPLOAD_GRACE_SECONDS", 1)
        .set("FIRST_CHECK_SECONDS", 1)
        .start()
        .await;
    let client = server.client();
    let mut upload = multipart_request(&AZURITE, PART_BYTES as u64 + 1);
    let created = client.create_new(&upload).await;
    let (id, key) = (text(&created["id"]), text(&created["key"]));
    AZURITE.send_part(key, &parts_of(&created)[1], b"c").await;
    client.check(id).await.expect(202);
    receiver.first_try(id, "upload.expired").await;
    assert!(AZURITE.head(key).await.is_none());

    upload["size"] = json!(FILE.len());
    let created = client.create_new(&upload).await;
    AZURITE.send_part(key, &parts_of(&created)[0], FILE).await;
    let id = text(&created["id"]);
    client.check(id).await.expect(202);
    client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    assert_eq!(AZURITE.get(key).await.1, FILE);
    AZURITE.delete(key).await;
}

/// As after a crash between joining the parts and recording it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finds_a_file_whose_parts_are_joined_already() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE] {
        let upload = multipart_request(bucket, FILE.len() as u64);
        let created = client.create_new(&upload).await;
        assert_eq!(send_file(&parts_of(&created)[0], FILE).await, 200);
        let (id, key) = (text(&created["id"]), text(&created["key"]));
        bucket.join(key, multipart_id(&created)).await;

        client.check(id).await.expect(202);
        let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
        assert_eq!(read["file"]["size"], FILE.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn verifies_a_file_that_replaces_the_parts() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE] {
        let upload = multipart_request(bucket, FILE.len() as u64);
        let created = client.create_new(&upload).await;
        let (id, key) = (text(&created["id"]), text(&created["key"]));
        bucket.put(key, "text/plain", FILE).await;
        client.check(id).await.expect(202);
        client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
        let parts = bucket.parts(key, multipart_id(&created)).await;
        assert!(parts.is_none(), "{}", bucket.alias);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn repeats_the_urls_of_the_parts() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let upload = multipart_request(&SEAWEEDFS, 2 * PART_BYTES as u64 + 1);
    let created = client.create("request-1", &upload).await.expect(201);
    let repeated = client.create("request-1", &upload).await.expect(200);
    assert_eq!(repeated, created);

    let mut whole = upload.clone();
    whole["multipart"] = json!(false);
    let answer = client.create("request-1", &whole).await;
    answer.expect_error(409, "idempotency_conflict");
    let answer = client.create("request-2", &upload).await;
    answer.expect_error(409, "key_taken");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn demands_parts_for_a_very_large_file() {
    const MAX_SINGLE_PUT_BYTES: u64 = 5 * 1024 * 1024 * 1024;
    const MAX_FILE_BYTES: u64 = 1000 * MAX_SINGLE_PUT_BYTES;
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let options = format!("max_file_bytes = {MAX_FILE_BYTES}");
    let server = ServerConfig::new(&database, &receiver)
        .bucket(SEAWEEDFS.alias, &SEAWEEDFS, &options)
        .start()
        .await;
    let client = server.client();
    let mut whole = upload_request(FILE);
    whole["size"] = json!(MAX_SINGLE_PUT_BYTES + 1);
    let answer = client.create("whole", &whole).await;
    answer.expect_error(422, "multipart_required");
    whole["size"] = json!(MAX_SINGLE_PUT_BYTES);
    client.create_new(&whole).await;

    for (size, part_size, count) in [
        (MAX_SINGLE_PUT_BYTES + 1, PART_BYTES as u64, 321),
        (MAX_FILE_BYTES, MAX_SINGLE_PUT_BYTES, 1000),
    ] {
        let created = client
            .create_new(&multipart_request(&SEAWEEDFS, size))
            .await;
        assert_eq!(created["multipart"]["part_size"], part_size);
        assert_eq!(parts_of(&created).len(), count);
    }

    for (size, code) in [
        (MAX_FILE_BYTES + 1, "file_too_large"),
        (0, "invalid_request"),
    ] {
        let upload = multipart_request(&SEAWEEDFS, size);
        client
            .create("refused", &upload)
            .await
            .expect_error(422, code);
    }
}
