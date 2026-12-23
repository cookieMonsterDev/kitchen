//! Files that differ from what their upload promised.

use serde_json::{Value, json};

use crate::support::{
    Database, SEAWEEDFS, Server, ServerConfig, WebhookReceiver, eventually, send_file,
    sha256_base64, text, upload_request,
};

const FILE: &[u8] = b"hello";

/// Not a picture, whatever its upload promised. A provider cannot tell.
const PAGE: &[u8] = b"<!DOCTYPE html><html><body>Hello</body></html>";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn rejects_and_deletes_a_file_of_another_size() {
    let database = Database::new();
    let upload = upload_request(FILE);
    rejects_and_deletes(&database, upload, "size_mismatch", async |key| {
        SEAWEEDFS.put(key, "text/plain", b"hello, world").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn rejects_and_deletes_a_file_stored_as_another_type() {
    let database = Database::new();
    let upload = upload_request(FILE);
    rejects_and_deletes(&database, upload, "content_type_mismatch", async |key| {
        SEAWEEDFS.put(key, "text/html", FILE).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn rejects_and_deletes_a_file_with_other_contents() {
    let database = Database::new();
    rejects_and_deletes(
        &database,
        page_as_picture(),
        "content_mismatch",
        async |key| {
            SEAWEEDFS.put(key, "image/png", PAGE).await;
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn rejects_and_deletes_a_file_with_another_checksum() {
    let database = Database::new();
    let mut upload = upload_request(FILE);
    upload["checksum_sha256"] = json!(sha256_base64(FILE));
    rejects_and_deletes(&database, upload, "checksum_mismatch", async |key| {
        SEAWEEDFS.put(key, "text/plain", b"hullo").await;
    })
    .await;
}

/// `store` puts a file at the key past the checks of the provider.
async fn rejects_and_deletes(
    database: &Database,
    upload: Value,
    code: &str,
    store: impl AsyncFn(&str),
) {
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(database, &receiver).await;
    let client = server.client();
    let created = client.create_new(&upload).await;
    let (id, key) = (text(&created["id"]), text(&created["key"]));
    store(key).await;
    client.check(id).await.expect(202);

    let rejected = receiver.first_try(id, "upload.rejected").await;
    let rejection = &rejected.event["data"]["rejection"];
    assert!(!text(&rejection["message"]).is_empty());
    let expected = json!({
        "type": "upload.rejected",
        "timestamp": rejected.event["timestamp"],
        "data": {
            "upload": {
                "id": id,
                "status": "rejected",
                "bucket": upload["bucket"],
                "key": key,
                "owner": upload["owner"],
                "external_id": null,
                "recipe": null,
                "metadata": upload["metadata"],
                "created_at": created["created_at"],
            },
            "file": null,
            "rejection": { "code": code, "message": rejection["message"] },
        },
    });
    assert_eq!(rejected.event, expected);

    let read = client.wait_until_delivered(id, &["upload.rejected"]).await;
    assert_eq!(read["status"], "rejected");
    assert_eq!(read["rejection"], *rejection);
    assert_eq!(read["file"], json!(null));
    assert_ne!(read["finished_at"], json!(null));

    eventually("the deletion of the file", async || {
        SEAWEEDFS.head(key).await.is_none().then_some(())
    })
    .await;
    server.stop();
    assert_eq!(receiver.received().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn gives_the_key_of_a_deleted_file_to_a_new_upload() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let mut upload = page_as_picture();
    let rejected_id = client.upload(&upload, PAGE).await;
    receiver.first_try(&rejected_id, "upload.rejected").await;

    upload["content_type"] = json!("text/html");
    let created = eventually("the deletion of the file", async || {
        let answer = client.create("again", &upload).await;
        if answer.status() == 201 {
            return Some(answer.expect(201));
        }
        answer.expect_error(409, "key_taken");
        None
    })
    .await;
    assert!(send_file(&created["request"], PAGE).await.is_success());
    let id = text(&created["id"]);
    client.check(id).await.expect(202);
    receiver.first_try(id, "file.ready").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn keeps_a_rejected_file_when_configured() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .bucket("seaweedfs", &SEAWEEDFS, "keep_rejected = true")
        .start()
        .await;
    let client = server.client();
    let upload = page_as_picture();
    let id = client.upload(&upload, PAGE).await;
    client.wait_until_delivered(&id, &["upload.rejected"]).await;

    let checked = client.check(&id).await.expect(202);
    assert_eq!(checked["status"], "rejected");
    let repeated = client.create("again", &upload).await;
    repeated.expect_error(409, "key_taken");
    server.stop();
    assert!(SEAWEEDFS.head(text(&upload["key"])).await.is_some());
    assert_eq!(receiver.received().len(), 1);
}

fn page_as_picture() -> Value {
    let mut upload = upload_request(PAGE);
    upload["content_type"] = json!("image/png");
    upload
}
