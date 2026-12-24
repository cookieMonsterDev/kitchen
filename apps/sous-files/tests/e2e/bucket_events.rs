//! Events of a bucket, which report files when no client does.

use reqwest::RequestBuilder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::support::{
    Answer, COMPLETION_EVENTS, Client, Database, EVENT_TOKEN, SEAWEEDFS, Server, ServerConfig,
    WebhookReceiver, send_file, text, unique_key, upload_request,
};

/// A server that finds no file in time without a signal.
async fn start(database: &Database, receiver: &WebhookReceiver) -> Server {
    let token_sha256 = hex::encode(Sha256::digest(EVENT_TOKEN));
    let options = format!("event_token_sha256 = \"{token_sha256}\"");
    ServerConfig::new(database, receiver)
        .bucket(SEAWEEDFS.alias, &SEAWEEDFS, &options)
        .set("FIRST_CHECK_SECONDS", 3600)
        .start()
        .await
}

/// Starts to send an event to a path below that of all events.
fn send(server: &Server, path: &str) -> RequestBuilder {
    let url = format!("{}/v1/bucket-events/{path}", server.url);
    reqwest::Client::new().post(url)
}

/// What SeaweedFS sends when it has stored a file.
fn stored(key: &str) -> Value {
    json!({
        "event_type": "create",
        "key": format!("/buckets/files/{key}"),
        "message": { "new_entry": { "name": "file.txt" } },
    })
}

async fn create(client: &Client, file: &[u8]) -> (String, Value) {
    let mut upload = upload_request(file);
    upload["key"] = json!(unique_key("red flower+50% für.txt"));
    let created = client.create_new(&upload).await;
    (text(&upload["key"]).to_owned(), created)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_an_upload_that_only_the_bucket_reports() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = start(&database, &receiver).await;
    let client = server.client();

    let alias = SEAWEEDFS.alias;
    let with_token = format!("{alias}?token={EVENT_TOKEN}");
    let s3 = |key: &str| {
        // Amazon S3 encodes keys like a form.
        let key: String = url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
        json!({ "Records": [{
            "eventName": "ObjectCreated:Put",
            "s3": { "bucket": { "name": "files" }, "object": { "key": key } },
        }] })
    };
    let sns = |key: &str| json!({ "Type": "Notification", "Message": s3(key).to_string() });

    for (file, event, request) in [
        (
            "bearer",
            &stored as &dyn Fn(&str) -> Value,
            send(&server, alias).bearer_auth(EVENT_TOKEN),
        ),
        (
            "password",
            &sns,
            send(&server, alias).basic_auth("sns", Some(EVENT_TOKEN)),
        ),
        ("query", &s3, send(&server, &with_token)),
    ] {
        let (key, created) = create(&client, file.as_bytes()).await;
        let status = send_file(&created["request"], file.as_bytes()).await;
        assert!(status.is_success(), "{status}");
        let body = event(&key).to_string();
        let answer = Answer::to(request.header("content-type", "text/plain").body(body)).await;
        assert_eq!(answer.expect(200), json!({}), "{file}");
        let id = text(&created["id"]);
        let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
        assert_eq!(read["status"], "completed", "{file}");
        SEAWEEDFS.delete(&key).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn believes_nothing_in_an_event() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = start(&database, &receiver).await;
    let client = server.client();
    let report = async |key: &str| {
        let request = send(&server, SEAWEEDFS.alias).bearer_auth(EVENT_TOKEN);
        Answer::to(request.json(&stored(key))).await.expect(200);
    };

    let (key, missing) = create(&client, b"missing").await;
    report(&key).await;
    // By the time a later upload has been checked, so has the first.
    let (key, created) = create(&client, b"stored").await;
    assert!(send_file(&created["request"], b"stored").await.is_success());
    report(&key).await;
    report(&key).await;
    let id = text(&created["id"]);
    client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    report(&key).await;
    let read = client.read(text(&missing["id"])).await.expect(200);
    assert_eq!(read["status"], "pending");
    assert_eq!(read["events"], json!([]));
    SEAWEEDFS.delete(&key).await;
}
