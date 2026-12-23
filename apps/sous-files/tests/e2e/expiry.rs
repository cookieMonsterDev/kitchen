//! Uploads whose file does not arrive in time.

use std::time::Duration;

use serde_json::json;

use crate::support::{
    Database, SEAWEEDFS, Server, ServerConfig, WebhookReceiver, send_file, text, time,
    upload_request,
};

const FILE: &[u8] = b"hello";

const GRACE_PERIOD: Duration = Duration::from_secs(1);

/// A server whose uploads expire after three seconds.
async fn impatient_server(database: &Database, receiver: &WebhookReceiver) -> Server {
    ServerConfig::new(database, receiver)
        .set("UPLOAD_URL_LIFETIME_SECONDS", 2)
        .set("UPLOAD_GRACE_SECONDS", GRACE_PERIOD.as_secs())
        .set("FIRST_CHECK_SECONDS", 1)
        .start()
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn completes_an_expired_upload_when_its_file_arrives() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = impatient_server(&database, &receiver).await;
    let client = server.client();
    let upload = upload_request(FILE);
    let created = client.create("request-1", &upload).await.expect(201);
    let id = text(&created["id"]);

    let expired = receiver.first_try(id, "upload.expired").await;
    let expected = json!({
        "type": "upload.expired",
        "timestamp": expired.event["timestamp"],
        "data": {
            "upload": {
                "id": id,
                "status": "expired",
                "bucket": upload["bucket"],
                "key": upload["key"],
                "owner": upload["owner"],
                "external_id": null,
                "recipe": null,
                "metadata": upload["metadata"],
                "created_at": created["created_at"],
            },
            "file": null,
        },
    });
    assert_eq!(expired.event, expected);
    let grace_period_end = time(&created["expires_at"]) + GRACE_PERIOD;
    let expired_at = time(&expired.event["timestamp"]);
    assert!(expired_at >= grace_period_end, "{expired_at}");

    assert_eq!(send_file(&created["request"], FILE).await, 403);
    let read = client.wait_until_delivered(id, &["upload.expired"]).await;
    assert_eq!(read["status"], "expired");
    assert_ne!(read["finished_at"], json!(null));
    let repeated = client.create("request-1", &upload).await.expect(200);
    assert_eq!(repeated["id"], id);
    assert_eq!(repeated.get("request"), None);

    // A completion call without a file changes nothing. By the time a later upload has
    // been checked, so has this one.
    client.check(id).await.expect(202);
    let later_id = client.upload(&upload_request(FILE), FILE).await;
    receiver.first_try(&later_id, "upload.completed").await;
    let read = client.wait_until_delivered(id, &["upload.expired"]).await;
    assert_eq!(read["status"], "expired");

    SEAWEEDFS
        .put(text(&upload["key"]), "text/plain", FILE)
        .await;
    client.check(id).await.expect(202);
    let completed = receiver.first_try(id, "upload.completed").await;
    assert_eq!(completed.event["data"]["upload"]["status"], "completed");
    assert_eq!(completed.event["data"]["file"]["size"], FILE.len());
    receiver.first_try(id, "file.ready").await;
    let types = ["upload.expired", "upload.completed", "file.ready"];
    let read = client.wait_until_delivered(id, &types).await;
    assert_eq!(read["status"], "completed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn gives_the_key_of_an_expired_upload_to_a_new_one() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = impatient_server(&database, &receiver).await;
    let client = server.client();
    let upload = upload_request(FILE);
    let expired_id = text(&client.create_new(&upload).await["id"]).to_owned();
    receiver.first_try(&expired_id, "upload.expired").await;

    let id = text(&client.create_new(&upload).await["id"]).to_owned();
    assert_ne!(id, expired_id);
    SEAWEEDFS
        .put(text(&upload["key"]), "text/plain", FILE)
        .await;
    client.check(&expired_id).await.expect(202);
    client.check(&id).await.expect(202);
    receiver.first_try(&id, "file.ready").await;
    let read = client.read(&expired_id).await.expect(200);
    assert_eq!(read["status"], "expired");
}
