//! Old records, which only a setting deletes.

use crate::support::{
    COMPLETION_EVENTS, Database, Server, ServerConfig, WebhookReceiver, eventually, text,
    upload_request,
};

const FILE: &[u8] = b"hello";

/// Sorts before the IDs of all uploads that the tests create.
const OLD_ID: &str = "upl_00000000000000000000000000000000";

/// Copies a completed upload to one that ended in 1970, because no test can wait for a week.
const COPY: &str = "INSERT INTO uploads (id, key, idempotency_key, finished_at, checks_end_at, \
    api_key_id, request_hash, bucket, holds_key, content_type, size, owner, metadata, status, \
    created_at, expires_at, check_requested, deletes_file, file) \
    SELECT $1, $2, 'old', 1, 1, api_key_id, request_hash, bucket, holds_key, content_type, size, \
    owner, metadata, status, 1, 1, check_requested, deletes_file, file FROM uploads WHERE id = $3";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn deletes_old_uploads_only_after_the_period_that_was_set() {
    let database = Database::new();
    if matches!(database, Database::Volume(_)) {
        return; // Its files are out of reach, and the program is the same.
    }
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let new_id = client.upload(&upload_request(FILE), FILE).await;
    client
        .wait_until_delivered(&new_id, &COMPLETION_EVENTS)
        .await;
    let mut old = upload_request(FILE);
    let mut connection = database.connect().await;
    let copy = sqlx::query(COPY)
        .bind(OLD_ID)
        .bind(text(&old["key"]))
        .bind(&new_id);
    copy.execute(&mut connection).await.unwrap();
    server.stop();

    // Uploads that go on show that the servers have done the rest of their work too. Those of the role
    // `processing` leave this to the others.
    let config = ServerConfig::new(&database, &receiver).set("COMPLETED_UPLOAD_RETENTION_DAYS", 7);
    let processing = config.clone().set("ROLE", "processing").start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    let id = client.upload(&upload_request(FILE), FILE).await;
    client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    client.read(OLD_ID).await.expect(200);
    server.stop();
    processing.stop();

    let server = config.start().await;
    let client = server.client();
    let is_gone = async || (client.read(OLD_ID).await.status() == 404).then_some(());
    eventually("the deletion of the old upload", is_gone).await;
    client.read(&new_id).await.expect(200);
    // Its file could still be there.
    old["owner"] = "bob".into();
    client
        .create("old", &old)
        .await
        .expect_error(409, "key_taken");
}
