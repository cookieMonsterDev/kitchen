//! Requests that the API refuses.

use reqwest::Method;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::support::{
    Answer, Client, Database, GARAGE, SEAWEEDFS, Server, ServerConfig, WebhookReceiver, eventually,
    text, unique_key, upload_request,
};

const FILE: &[u8] = b"hello";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn requires_a_known_api_key() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let http = reqwest::Client::new();
    for (method, path) in [
        (Method::POST, "/v1/uploads"),
        (Method::GET, "/v1/uploads/upl_1"),
        (Method::POST, "/v1/uploads/upl_1/check"),
        (Method::POST, "/v1/events/evt_1/redeliver"),
    ] {
        let url = format!("{}{path}", server.url);
        let request = || http.request(method.clone(), &url);
        for request in [
            request(),
            request().bearer_auth("unknown"),
            request().basic_auth("web", Some("unknown")),
        ] {
            Answer::to(request).await.expect_error(401, "unauthorized");
        }
    }
}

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
async fn hides_the_uploads_of_other_api_keys() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .api_key("other", &["seaweedfs"], "")
        .start()
        .await;
    let id = server.client().upload(&upload_request(FILE), FILE).await;
    let event_id = receiver.first_try(&id, "file.ready").await.event_id;

    let other = server.client_of("other");
    for answer in [
        other.read(&id).await,
        other.check(&id).await,
        other.redeliver(&event_id).await,
        server.client().read("upl_unknown").await,
        server.client().read("upl_%00").await,
        server.client().redeliver("evt_unknown").await,
    ] {
        answer.expect_error(404, "not_found");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn explains_invalid_requests() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();

    for (field, value) in [
        ("bucket", json!(null)),
        ("key", json!("")),
        ("key", json!("/a")),
        ("key", json!("a//b")),
        ("key", json!("a/../b")),
        ("key", json!("a/./b")),
        ("key", json!("a\\b")),
        ("key", json!("a\u{0}b")),
        ("key", json!("cat.png.outputs/small.webp")),
        ("key", json!("k".repeat(901))),
        ("content_type", json!("png")),
        ("size", json!(-1)),
        ("size", json!("5")),
        ("checksum_sha256", json!("2cf24dba5fb0a30e26e83b2ac5b9e29e")),
        ("owner", json!("")),
        ("owner", json!("a\nb")),
        ("owner", json!("o".repeat(256))),
        ("metadata", json!([1])),
        ("metadata", json!({ "note": "n".repeat(8 * 1024) })),
        ("webhook_url", json!("https://example.com")),
    ] {
        let mut upload = upload_request(FILE);
        upload[field] = value;
        let message = client
            .create("invalid", &upload)
            .await
            .expect_error(422, "invalid_request");
        assert!(message.contains(field), "{field}: {message}");
    }
    let complete = upload_request(FILE);
    for field in ["bucket", "key", "content_type", "size", "owner"] {
        let mut upload = complete.clone();
        upload.as_object_mut().unwrap().remove(field);
        let message = client
            .create("invalid", &upload)
            .await
            .expect_error(422, "invalid_request");
        assert!(message.contains(field), "{field}: {message}");
    }

    let create = || {
        client
            .request(Method::POST, "/v1/uploads")
            .header("content-type", "application/json")
    };
    let body = complete.to_string();
    let long_key = "k".repeat(256);
    for request in [
        create(),
        create().header("idempotency-key", ""),
        create().header("idempotency-key", "a b"),
        create().header("idempotency-key", &long_key),
    ] {
        let answer = Answer::to(request.body(body.clone())).await;
        let message = answer.expect_error(422, "invalid_request");
        assert!(message.contains("Idempotency-Key"), "{message}");
    }

    let create = || create().header("idempotency-key", "invalid");
    let malformed = create().body("{ \"bucket\": ");
    Answer::to(malformed)
        .await
        .expect_error(400, "malformed_json");
    let too_large = format!("{body}{}", " ".repeat(64 * 1024));
    Answer::to(create().body(too_large))
        .await
        .expect_error(413, "body_too_large");
    let form = client
        .request(Method::POST, "/v1/uploads")
        .header("idempotency-key", "invalid")
        .header("content-type", "text/plain")
        .body(body.clone());
    Answer::to(form)
        .await
        .expect_error(415, "unsupported_media_type");

    Answer::to(client.request(Method::GET, "/v1/unknown"))
        .await
        .expect_error(404, "not_found");
    Answer::to(client.request(Method::DELETE, "/v1/uploads/upl_1"))
        .await
        .expect_error(405, "method_not_allowed");

    // None of these requests used up its idempotency key or the bucket key.
    client.create("invalid", &complete).await.expect(201);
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
