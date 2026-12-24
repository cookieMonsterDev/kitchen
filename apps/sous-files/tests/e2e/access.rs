//! Requests that the API refuses.

use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{
    Client, Database, GARAGE, SEAWEEDFS, ServerConfig, WebhookReceiver, eventually, text,
    unique_key, upload_request,
};

const FILE: &[u8] = b"hello";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn limits_an_api_key_to_its_buckets_and_prefixes() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let prefix = unique_key("");
    let server = ServerConfig::new(&database, &receiver)
        .api_key(
            "limited",
            &["garage"],
            &format!("key_prefixes = [\"{prefix}ann/\", \"{prefix}bob/\"]"),
        )
        .start()
        .await;
    let client = server.client_of("limited");
    let request = |bucket: &str, key: &str| {
        let mut upload = upload_request(FILE);
        upload["bucket"] = json!(bucket);
        upload["key"] = json!(format!("{prefix}{key}"));
        upload
    };

    client.create_new(&request("garage", "ann/a.txt")).await;
    client.create_new(&request("garage", "bob/a.txt")).await;
    for (bucket, key) in [
        ("garage", "carol/a.txt"),
        ("garage", "ann"),
        ("seaweedfs", "ann/b.txt"),
        ("unknown", "ann/b.txt"),
    ] {
        client
            .create("refused", &request(bucket, key))
            .await
            .expect_error(403, "forbidden");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn applies_the_limits_of_a_bucket() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let options = "max_file_bytes = 10\ncontent_types = [\"image/*\", \"text/plain\"]";
    let server = ServerConfig::new(&database, &receiver)
        .bucket("garage", &GARAGE, options)
        .start()
        .await;
    let client = server.client();
    let request = |content_type: &str, size: u64| {
        let mut upload = upload_request(FILE);
        upload["bucket"] = json!("garage");
        upload["content_type"] = json!(content_type);
        upload["size"] = json!(size);
        upload
    };

    client.create_new(&request("image/png", 10)).await;
    client.create_new(&request("text/plain", 0)).await;
    client
        .create("large", &request("image/png", 11))
        .await
        .expect_error(422, "file_too_large");
    client
        .create("html", &request("text/html", 10))
        .await
        .expect_error(422, "content_type_not_allowed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn limits_the_request_rate_of_an_api_key() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .api_key("slow", &["seaweedfs"], "requests_per_second = 1")
        .start()
        .await;
    let slow = server.client_of("slow");
    slow.read("upl_unknown")
        .await
        .expect_error(404, "not_found");
    let limited = eventually("the limit", async || {
        let answer = slow.read("upl_unknown").await;
        (answer.status() != 404).then_some(answer)
    })
    .await;
    let retry_after = limited.retry_after();
    limited.expect_error(429, "rate_limited");

    let other = server.client().read("upl_unknown").await;
    other.expect_error(404, "not_found");
    sleep(retry_after).await;
    slow.read("upl_unknown")
        .await
        .expect_error(404, "not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn limits_waiting_uploads() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let limits = "max_waiting_uploads = 2\nmax_waiting_uploads_per_owner = 1";
    let server = ServerConfig::new(&database, &receiver)
        .api_key("limited", &["seaweedfs"], limits)
        .start()
        .await;
    let client = server.client_of("limited");
    let request = |owner: &str| {
        let mut upload = upload_request(FILE);
        upload["owner"] = json!(owner);
        upload
    };
    let expect_limit = async |client: &Client, upload: &Value| {
        let answer = client.create("refused", upload).await;
        answer.expect_error(429, "too_many_waiting_uploads");
    };

    let first = client.create_new(&request("ann")).await;
    expect_limit(&client, &request("ann")).await;
    client.create_new(&request("bob")).await;
    expect_limit(&client, &request("carol")).await;
    server.client().create_new(&request("ann")).await;

    // A completed upload no longer waits.
    let (id, key) = (text(&first["id"]), text(&first["key"]));
    SEAWEEDFS.put(key, "text/plain", FILE).await;
    client.check(id).await.expect(202);
    client
        .wait_until(id, |upload| upload["status"] == "completed")
        .await;
    client.create("refused", &request("ann")).await.expect(201);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn refuses_requests_beyond_its_capacity() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("MAX_CONCURRENT_REQUESTS", 1)
        .start()
        .await;
    let client = server.client();
    let open_request = client.open_request().await;
    client
        .read("upl_unknown")
        .await
        .expect_error(503, "unavailable");
    assert_eq!(server.status("/health/live").await, Some(200));
    assert_eq!(server.status("/health/ready").await, Some(200));

    drop(open_request);
    eventually("a free slot", async || {
        let answer = client.read("upl_unknown").await;
        (answer.status() == 404).then_some(())
    })
    .await;
}
