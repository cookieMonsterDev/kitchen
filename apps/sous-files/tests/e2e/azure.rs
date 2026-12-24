//! What differs at Azure Blob Storage: its URLs enforce neither size, content type nor
//! checksum, and it knows no multipart uploads.

use serde_json::{Value, json};

use crate::support::{
    AZURITE, COMPLETION_EVENTS, Database, Server, WebhookReceiver, eventually, send_file,
    sha256_base64, text, unique_key, upload_request,
};

const FILE: &[u8] = b"hello";

fn azure_request(size: usize) -> Value {
    let mut upload = upload_request(FILE);
    upload["bucket"] = json!(AZURITE.alias);
    upload["size"] = json!(size);
    upload
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_an_upload_with_a_checksum() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let mut upload = azure_request(FILE.len());
    upload["key"] = json!(unique_key("Größe 1+2 猫.txt"));
    upload["checksum_sha256"] = json!(sha256_base64(FILE));
    let created = client.create("request-1", &upload).await.expect(201);
    let repeated = client.create("request-1", &upload).await.expect(200);
    assert_eq!(repeated, created);

    let (id, key) = (text(&created["id"]), text(&created["key"]));
    let request = &created["request"];
    assert_eq!(request["method"], "PUT");
    let url_start = format!("{}?", AZURITE.url(key));
    assert!(text(&request["url"]).starts_with(&url_start));
    let headers = json!({ "content-type": "text/plain", "x-ms-blob-type": "BlockBlob" });
    assert_eq!(request["headers"], headers);
    assert_eq!(send_file(request, FILE).await, 201);
    assert_eq!(send_file(request, b"other").await, 403, "the key is taken");

    client.check(id).await.expect(202);
    let completed = receiver.first_try(id, "upload.completed").await;
    let expected = json!({
        "size": FILE.len(),
        "content_type": "text/plain",
        "checksum_sha256": upload["checksum_sha256"],
        "version": { "etag": AZURITE.etag(key).await, "version_id": null },
        "media": null,
    });
    assert_eq!(completed.event["data"]["file"], expected);
    let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    assert_eq!(read["file"], expected);
    assert_eq!(send_file(request, b"other").await, 403, "still taken");
    assert_eq!(AZURITE.get(key).await.1, FILE);
    AZURITE.delete(key).await;
}

/// The presigned request itself can store such files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn rejects_and_deletes_what_the_url_does_not_refuse() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let (text_type, unknown_type) = ("text/plain", "application/octet-stream");
    for (promised_type, file, sent_type, code) in [
        (text_type, &b"hello, world"[..], text_type, "size_mismatch"),
        (text_type, b"hullo", text_type, "checksum_mismatch"),
        (text_type, FILE, "text/html", "content_type_mismatch"),
        (unknown_type, FILE, "text/html", "content_type_mismatch"),
        // Browsers ignore the parameter, whatever its bytes.
        (unknown_type, FILE, "text/html;x=é", "content_type_mismatch"),
    ] {
        let mut upload = azure_request(FILE.len());
        upload["content_type"] = json!(promised_type);
        upload["checksum_sha256"] = json!(sha256_base64(FILE));
        let created = client.create_new(&upload).await;
        let (id, key) = (text(&created["id"]), text(&created["key"]));
        let mut request = created["request"].clone();
        request["headers"]["content-type"] = json!(sent_type);
        assert_eq!(send_file(&request, file).await, 201);
        client.check(id).await.expect(202);

        let read = client.wait_until_delivered(id, &["upload.rejected"]).await;
        assert_eq!(read["rejection"]["code"], code);
        eventually("the deletion of the file", async || {
            AZURITE.head(key).await.is_none().then_some(())
        })
        .await;
    }
}

/// A client can make one with its URL, as a copy of a file elsewhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn rejects_a_file_without_a_type() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    for promised_type in ["text/plain", "application/octet-stream"] {
        let mut upload = azure_request(FILE.len());
        upload["content_type"] = json!(promised_type);
        let created = client.create_new(&upload).await;
        let (id, key) = (text(&created["id"]), text(&created["key"]));
        AZURITE.put(key, promised_type, FILE).await;
        AZURITE.clear_content_type(key).await;
        client.check(id).await.expect(202);

        let read = client.wait_until_delivered(id, &["upload.rejected"]).await;
        assert_eq!(read["rejection"]["code"], "content_type_mismatch");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn rejects_and_deletes_an_archived_file() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let created = client.create_new(&azure_request(FILE.len())).await;
    let mut request = created["request"].clone();
    request["headers"]["x-ms-access-tier"] = json!("Archive");
    assert_eq!(send_file(&request, FILE).await, 201);
    let id = text(&created["id"]);
    client.check(id).await.expect(202);

    let read = client.wait_until_delivered(id, &["upload.rejected"]).await;
    assert_eq!(read["rejection"]["code"], "unreadable");
    eventually("the deletion of the file", async || {
        let file = AZURITE.head(text(&created["key"])).await;
        file.is_none().then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn refuses_a_taken_key() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    for multipart in [false, true] {
        let mut upload = azure_request(5);
        upload["multipart"] = json!(multipart);
        let key = text(&upload["key"]);
        AZURITE.put(key, "text/plain", b"other").await;
        let answer = client.create(key, &upload).await;
        answer.expect_error(409, "key_taken");
        AZURITE.delete(key).await;
        client.create(key, &upload).await.expect(201);
    }
}
