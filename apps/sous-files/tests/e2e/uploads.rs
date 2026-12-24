//! Creating uploads, sending their files and learning about the result.

use std::{collections::BTreeSet, time::Duration};

use futures_util::future::join_all;
use jiff::{SignedDuration, Timestamp};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{
    AZURITE, Answer, Bucket, COMPLETION_EVENTS, Database, GARAGE, METADATA_MARKER, SEAWEEDFS,
    Server, ServerConfig, WebhookReceiver, send_file, sha256_base64, text, time, unique_key,
    upload_request,
};

const FILE: &[u8] = b"hello";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_an_upload_at_seaweedfs() {
    let database = Database::new();
    completes_an_upload(&database, &SEAWEEDFS, &["if-none-match"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_an_upload_at_garage() {
    let database = Database::new();
    completes_an_upload(&database, &GARAGE, &[]).await;
}

async fn completes_an_upload(database: &Database, bucket: &Bucket, create_only: &[&str]) {
    const CONTENT_TYPE: &str = "text/plain; charset=utf-8";
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(database, &receiver).await;
    let client = server.client();
    let key = unique_key("Größe 1+2 猫.txt");
    let metadata = json!({
        "note": METADATA_MARKER,
        "nul": "a\u{0}b",
        "text": "Größe, 猫, 𝄞, \"quoted\"\n",
        "nested": { "list": [1, 2.5, 9_007_199_254_740_993_u64, null, true] },
    });
    let checksum = sha256_base64(FILE);

    let created = client
        .create_new(&json!({
            "bucket": bucket.alias,
            "key": key,
            "content_type": CONTENT_TYPE,
            "size": FILE.len(),
            "checksum_sha256": checksum,
            "owner": "Zoë",
            "external_id": "file 7",
            "metadata": metadata,
        }))
        .await;
    let expected = json!({
        "id": created["id"],
        "status": "pending",
        "bucket": bucket.alias,
        "key": key,
        "content_type": CONTENT_TYPE,
        "size": FILE.len(),
        "checksum_sha256": checksum,
        "owner": "Zoë",
        "external_id": "file 7",
        "recipe": null,
        "metadata": metadata,
        "created_at": created["created_at"],
        "expires_at": created["expires_at"],
        "finished_at": null,
        "file": null,
        "rejection": null,
        "request": created["request"],
    });
    assert_eq!(created, expected);
    let id = text(&created["id"]);
    assert!(id.starts_with("upl_"));
    let created_at = time(&created["created_at"]);
    assert!(is_recent(created_at));
    let lifetime = time(&created["expires_at"]).duration_since(created_at);
    assert_eq!(lifetime, SignedDuration::from_hours(1));

    let request = &created["request"];
    assert_eq!(request["method"], "PUT");
    let url_start = format!("{}?", bucket.url(&key));
    assert!(text(&request["url"]).starts_with(&url_start));
    let mut headers = json!({ "content-type": CONTENT_TYPE, "x-amz-checksum-sha256": checksum });
    for name in create_only {
        headers[name] = json!("*");
    }
    assert_eq!(request["headers"], headers);
    let status = send_file(request, FILE).await;
    assert!(status.is_success(), "{status}");

    let waiting = client.check(id).await.expect(202);
    assert_eq!(waiting["id"], id);
    assert_eq!(waiting.get("request"), None);

    let completed = receiver.first_try(id, "upload.completed").await;
    let ready = receiver.first_try(id, "file.ready").await;
    assert_ne!(completed.event_id, ready.event_id);
    let file = json!({
        "size": FILE.len(),
        "content_type": CONTENT_TYPE,
        "checksum_sha256": checksum,
        "version": { "etag": bucket.etag(&key).await, "version_id": null },
        "media": null,
    });
    for (delivery, event_type) in [(&completed, "upload.completed"), (&ready, "file.ready")] {
        let mut expected = json!({
            "type": event_type,
            "timestamp": delivery.event["timestamp"],
            "data": {
                "upload": {
                    "id": id,
                    "status": "completed",
                    "bucket": bucket.alias,
                    "key": key,
                    "owner": "Zoë",
                    "external_id": "file 7",
                    "recipe": null,
                    "metadata": metadata,
                    "created_at": created["created_at"],
                },
                "file": file,
            },
        });
        if event_type == "file.ready" {
            expected["data"]["jobs"] = json!([]);
        }
        assert_eq!(delivery.event, expected);
        let happened_at = time(&delivery.event["timestamp"]);
        assert!(happened_at >= created_at && is_recent(happened_at));
        assert_eq!(delivery.header("content-type"), "application/json");
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            delivery.header("user-agent"),
            format!("sous-files/{version}")
        );
        assert!(!delivery.headers.contains_key("traceparent"));
    }

    let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    let event = |index: usize, event_id: &str| {
        json!({
            "id": event_id,
            "type": COMPLETION_EVENTS[index],
            "status": "delivered",
            "tries": 1,
            "last_error": null,
            "created_at": read["events"][index]["created_at"],
        })
    };
    let mut expected = created.clone();
    expected.as_object_mut().unwrap().remove("request");
    expected["status"] = json!("completed");
    expected["finished_at"] = read["finished_at"].clone();
    expected["file"] = file;
    expected["jobs"] = json!([]);
    expected["events"] = json!([event(0, &completed.event_id), event(1, &ready.event_id)]);
    assert_eq!(read, expected);
    let finished_at = time(&read["finished_at"]);
    assert!(finished_at >= created_at && is_recent(finished_at));

    let checked = client.check(id).await.expect(202);
    assert_eq!(checked["status"], "completed");
    server.stop();
    assert_eq!(receiver.received().len(), 2);
}

/// Clients promise this type when they know no better one. SeaweedFS then reports a type
/// that it guesses from the end of the key, here `.txt`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_an_upload_of_an_unknown_type() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE, &AZURITE] {
        let mut upload = upload_request(FILE);
        upload["bucket"] = json!(bucket.alias);
        upload["content_type"] = json!("application/octet-stream");
        let id = client.upload(&upload, FILE).await;
        let read = client
            .wait_until(&id, |upload| upload["status"] != "pending")
            .await;
        assert_eq!(read["rejection"], json!(null), "{}", bucket.alias);
        assert_eq!(read["file"]["content_type"], "application/octet-stream");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn finds_a_file_without_a_completion_call() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("FIRST_CHECK_SECONDS", 1)
        .start()
        .await;
    let created = server.client().create_new(&upload_request(FILE)).await;
    // Long enough for the first check, which finds nothing. A later one finds the file.
    sleep(Duration::from_millis(1500)).await;
    assert!(send_file(&created["request"], FILE).await.is_success());

    let id = text(&created["id"]);
    receiver.first_try(id, "upload.completed").await;
    receiver.first_try(id, "file.ready").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn returns_the_same_upload_for_a_repeated_request() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .api_key("other", &["seaweedfs"], "")
        .start()
        .await;
    let client = server.client();
    let key = unique_key("file.txt");
    let request = |size: usize| -> Value {
        json!({
            "bucket": "seaweedfs", "key": key, "content_type": "text/plain", "size": size,
            "owner": "ann", "metadata": { "a": 1, "b": [2] },
        })
    };
    let created = client.create("request-1", &request(5)).await.expect(201);
    let repeated = client.create("request-1", &request(5)).await.expect(200);
    assert_eq!(repeated, created);

    let reordered = format!(
        r#"{{ "metadata": {{"b":[2],  "a":1}}, "owner":"ann","size":5,
              "content_type":"text/plain", "key":"{key}", "bucket":"seaweedfs" }}"#
    );
    let request_reordered = client
        .request(Method::POST, "/v1/uploads")
        .header("idempotency-key", "request-1")
        .header("content-type", "application/json")
        .body(reordered);
    assert_eq!(Answer::to(request_reordered).await.expect(200), created);

    client
        .create("request-1", &request(6))
        .await
        .expect_error(409, "idempotency_conflict");

    let other_upload = server
        .client_of("other")
        .create("request-1", &upload_request(FILE))
        .await
        .expect(201);
    assert_ne!(other_upload["id"], created["id"]);

    let id = text(&created["id"]);
    assert!(send_file(&created["request"], FILE).await.is_success());
    client.check(id).await.expect(202);
    receiver.first_try(id, "file.ready").await;
    let repeated = client.create("request-1", &request(5)).await.expect(200);
    assert_eq!(repeated["id"], id);
    assert_eq!(repeated["status"], "completed");
    assert_eq!(repeated.get("request"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn creates_one_upload_for_simultaneous_requests() {
    let database = Database::new();
    const REQUESTS: usize = 10;
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();

    let request = upload_request(FILE);
    let answers = join_all((0..REQUESTS).map(|_| client.create("request-1", &request))).await;
    let created_count = answers
        .iter()
        .filter(|answer| answer.status() == 201)
        .count();
    assert_eq!(created_count, 1);
    let ids: BTreeSet<String> = answers
        .into_iter()
        .map(|answer| {
            let status = answer.status();
            assert!(matches!(status, 200 | 201), "{status}");
            text(&answer.expect(status)["id"]).to_owned()
        })
        .collect();
    assert_eq!(ids.len(), 1);

    let request = upload_request(FILE);
    let idempotency_keys: Vec<_> = (0..REQUESTS)
        .map(|number| format!("key-{number}"))
        .collect();
    let answers = join_all(
        idempotency_keys
            .iter()
            .map(|key| client.create(key, &request)),
    )
    .await;
    let (created, refused): (Vec<_>, Vec<_>) = answers
        .into_iter()
        .partition(|answer| answer.status() == 201);
    assert_eq!(created.len(), 1);
    for answer in refused {
        answer.expect_error(409, "key_taken");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn refuses_a_taken_key() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();

    let held_by_an_upload = upload_request(FILE);
    client.create("first", &held_by_an_upload).await.expect(201);
    client
        .create("second", &held_by_an_upload)
        .await
        .expect_error(409, "key_taken");

    let stored_without_an_upload = upload_request(FILE);
    let key = text(&stored_without_an_upload["key"]);
    SEAWEEDFS.put(key, "text/plain", FILE).await;
    client
        .create("third", &stored_without_an_upload)
        .await
        .expect_error(409, "key_taken");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn limits_what_a_url_can_store_at_seaweedfs() {
    let database = Database::new();
    let (request, key) = limits_what_a_url_can_store(&database, &SEAWEEDFS).await;
    let etag = SEAWEEDFS.etag(&key).await;
    let status = send_file(&request, FILE).await.as_u16();
    assert!(matches!(status, 409 | 412), "{status}");
    assert_eq!(SEAWEEDFS.etag(&key).await, etag);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn limits_what_a_url_can_store_at_garage() {
    let database = Database::new();
    limits_what_a_url_can_store(&database, &GARAGE).await;
}

/// Returns the request that finally stored a file, and its key.
async fn limits_what_a_url_can_store(database: &Database, bucket: &Bucket) -> (Value, String) {
    const SAME_SIZE: &[u8] = b"hullo";
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(database, &receiver).await;
    let client = server.client();

    let mut upload = upload_request(FILE);
    upload["bucket"] = json!(bucket.alias);
    let request = client.create_new(&upload).await["request"].take();
    let status = send_file(&request, b"hello, world").await;
    assert_eq!(status, 403, "another size");
    let mut other_type = request.clone();
    other_type["headers"]["content-type"] = json!("text/html");
    let status = send_file(&other_type, FILE).await;
    assert_eq!(status, 403, "another type");
    assert!(bucket.head(text(&upload["key"])).await.is_none());

    let mut upload = upload_request(FILE);
    upload["bucket"] = json!(bucket.alias);
    upload["checksum_sha256"] = json!(sha256_base64(FILE));
    let key = text(&upload["key"]);
    let request = client.create_new(&upload).await["request"].take();
    let status = send_file(&request, SAME_SIZE).await;
    assert!(status.is_client_error(), "other contents: {status}");
    let mut other_checksum = request.clone();
    other_checksum["headers"]["x-amz-checksum-sha256"] = json!(sha256_base64(SAME_SIZE));
    let status = send_file(&other_checksum, SAME_SIZE).await;
    assert_eq!(status, 403, "another checksum");
    assert!(bucket.head(key).await.is_none());

    let status = send_file(&request, FILE).await;
    assert!(status.is_success(), "{status}");
    (request, key.to_owned())
}

/// Leaves room for the clock of a container.
fn is_recent(time: Timestamp) -> bool {
    (Timestamp::now() - time).abs() < SignedDuration::from_mins(1)
}
