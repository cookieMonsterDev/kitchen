//! Requests against the router with a real store. Requests that reach the bucket are
//! covered by the end-to-end tests.

use std::{num::NonZeroU32, time::Duration};

use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::{StreamExt, future::join_all};
use jiff::Timestamp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use super::{admission::OPEN_LISTS, *};
use crate::{
    config::{BucketConfig, Provider},
    model::{
        EventType, JobClass, JobError, Multipart, NewJob, NewUpload, Output, Rejection, Upload,
    },
    storage::{Bucket, testing::scripted_bucket},
    store::{
        CreateOutcome,
        testing::{CheckReason, TestDatabase, new_job},
    },
    testing::{LEASE, NO_LIMITS, api_key, bucket_config, file, new_upload, upload_settings},
    webhooks::{job_events, upload_event},
};

struct Node {
    router: Router,
    store: Store,
    _database: TestDatabase,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Answer {
    fn assert_error(&self, status: u16, code: &str) {
        assert_eq!(self.status, status, "{}", self.body);
        assert_eq!(self.body["error"]["code"], code, "{}", self.body);
        assert!(self.body["error"]["message"].is_string(), "{}", self.body);
        assert_eq!(self.headers["content-type"], "application/json");
    }

    fn retry_after(&self) -> u64 {
        self.headers["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap()
    }
}

fn bucket() -> Bucket {
    let config = BucketConfig {
        content_types: vec!["image/*".to_owned().try_into().unwrap()],
        ..bucket_config(Provider::Seaweedfs, "http://bucket.invalid")
    };
    Bucket::new(config, reqwest::Client::new())
}

impl Node {
    async fn start() -> Self {
        let limited = ApiKey {
            key_prefixes: vec!["ann/".to_owned(), "bob/".to_owned()],
            ..api_key("limited")
        };
        let slow = ApiKey {
            requests_per_second: NonZeroU32::MIN,
            ..api_key("slow")
        };
        Self::with(vec![api_key("web"), limited, slow], 10).await
    }

    async fn with(api_keys: Vec<ApiKey>, max_concurrent_requests: u32) -> Self {
        Self::with_bucket(bucket(), api_keys, max_concurrent_requests).await
    }

    async fn with_bucket(
        photos: Bucket,
        api_keys: Vec<ApiKey>,
        max_concurrent_requests: u32,
    ) -> Self {
        let database = TestDatabase::new();
        let store = database.open().await;
        let config = ApiConfig {
            api_keys,
            uploads: upload_settings(),
            recipes: Arc::default(),
            max_concurrent_requests,
            lease_duration: LEASE,
            client: reqwest::Client::new(),
            telemetry: Telemetry::default(),
        };
        // `videos` exists, but no API key may use it.
        let buckets = [("photos", photos), ("videos", bucket())]
            .map(|(alias, bucket)| (alias.to_owned(), Arc::new(bucket)));
        Self {
            router: router(store.clone(), Arc::new(Buckets::from(buckets)), config),
            store,
            _database: database,
        }
    }

    async fn send(&self, request: Request<Body>) -> Answer {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        Answer {
            status: parts.status,
            headers: parts.headers,
            body: serde_json::from_slice(&body).unwrap_or_default(),
        }
    }

    async fn call(&self, method: &str, path: &str) -> Answer {
        self.call_as("web", method, path).await
    }

    async fn call_as(&self, api_key: &str, method: &str, path: &str) -> Answer {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {api_key}-secret"));
        self.send(request.body(Body::empty()).unwrap()).await
    }

    /// Asks for a download URL of the upload of [`Self::record`].
    async fn download(&self, body: &Value) -> Answer {
        let request = Request::post("/v1/uploads/upl_1/download")
            .header("authorization", "Bearer web-secret")
            .header("content-type", "application/json")
            .body(body.to_string().into());
        self.send(request.unwrap()).await
    }

    async fn create(&self, body: &Value) -> Answer {
        self.send(create_request("web", body.to_string())).await
    }

    /// Records the upload that [`upload_request`] asks for, created `age` ago.
    async fn record(&self, age: Duration) -> Upload {
        self.record_request(upload_request(), age).await
    }

    async fn record_request(&self, request: Value, age: Duration) -> Upload {
        let request: uploads::CreateRequest = serde_json::from_value(request).unwrap();
        let created_at = Timestamp::now() - age;
        let upload = NewUpload {
            id: "upl_1".to_owned(),
            idempotency_key: "request-1".to_owned(),
            request_hash: request.hash(),
            created_at,
            expires_at: created_at + Duration::from_secs(60),
            recipe: request.recipe,
            metadata: request.metadata,
            multipart: request.multipart.then(|| Multipart {
                id: "id".to_owned(),
                part_size: 40,
            }),
            ..new_upload(&request.key)
        };
        let outcome = self.store.create_upload(upload, NO_LIMITS).await.unwrap();
        assert!(matches!(outcome, CreateOutcome::Created(_)));
        self.store
            .upload("web", "upl_1")
            .await
            .unwrap()
            .unwrap()
            .upload
    }

    /// Records the upload of [`Self::record`] with its file. Returns the ID of the event.
    async fn record_completed(&self, jobs: Vec<NewJob>) -> String {
        let upload = self.record(Duration::ZERO).await;
        let event = upload_event(EventType::UploadCompleted, &upload);
        let event_id = event.id.clone();
        let checks = self
            .store
            .take_checks_for(CheckReason::Schedule, "photos", 1, LEASE)
            .await
            .unwrap();
        let is_recorded = self
            .store
            .complete_upload(&checks[0].lease, &file(), jobs, vec![event])
            .await
            .unwrap();
        assert!(is_recorded);
        event_id
    }
}

fn upload_request() -> Value {
    json!({
        "bucket": "photos",
        "key": "ann/cat.png",
        "content_type": "image/png",
        "size": 42,
        "owner": "ann",
        "metadata": { "album": "été\0" },
    })
}

fn create_request(api_key: &str, body: impl Into<Body>) -> Request<Body> {
    Request::post("/v1/uploads")
        .header("authorization", format!("Bearer {api_key}-secret"))
        .header("content-type", "application/json")
        .header("idempotency-key", "request-1")
        .body(body.into())
        .unwrap()
}

fn unfinished_body() -> Body {
    Body::from_stream(futures_util::stream::pending::<Result<Vec<u8>, String>>())
}

#[tokio::test]
async fn requires_a_known_api_key() {
    let node = Node::start().await;
    for authorization in [
        "",
        "Bearer",
        "Bearer ",
        "Bearer other-secret",
        "Basic web-secret",
        "web-secret",
    ] {
        let request = Request::get("/v1/uploads/upl_1").header("authorization", authorization);
        let answer = node.send(request.body(Body::empty()).unwrap()).await;
        answer.assert_error(401, "unauthorized");
        assert_eq!(answer.headers["www-authenticate"], "Bearer");
    }
    let request = Request::get("/v1/uploads/upl_1").body(Body::empty());
    let answer = node.send(request.unwrap()).await;
    answer.assert_error(401, "unauthorized");
    for (method, path) in [
        ("GET", "/v1/uploads"),
        ("GET", "/v1/jobs"),
        ("GET", "/v1/events"),
        ("POST", "/v1/uploads"),
        ("POST", "/v1/uploads/upl_1/check"),
        ("POST", "/v1/uploads/upl_1/download"),
        ("POST", "/v1/jobs/job_1/retry"),
        ("POST", "/v1/events/evt_1/redeliver"),
    ] {
        let answer = node.call_as("other", method, path).await;
        answer.assert_error(401, "unauthorized");
    }
    let request = Request::get("/v1/uploads/upl_1").header("authorization", "bearer web-secret");
    let answer = node.send(request.body(Body::empty()).unwrap()).await;
    answer.assert_error(404, "not_found");
}

#[tokio::test]
async fn limits_the_requests_of_one_api_key() {
    let node = Node::start().await;
    let path = "/v1/uploads/upl_1";
    assert_eq!(node.call_as("slow", "GET", path).await.status, 404);

    let answer = node.call_as("slow", "GET", path).await;
    answer.assert_error(429, "rate_limited");
    assert_eq!(answer.retry_after(), 1);
    assert_eq!(node.call_as("web", "GET", path).await.status, 404);
}

#[tokio::test]
async fn refuses_requests_beyond_its_capacity_but_not_probes() {
    let node = Node::with(vec![api_key("web")], 0).await;
    let answer = node.call("GET", "/v1/uploads/upl_1").await;
    answer.assert_error(503, "unavailable");
    assert_eq!(answer.retry_after(), 1);
    for path in ["/health/live", "/health/ready"] {
        let request = Request::get(path).body(Body::empty()).unwrap();
        assert_eq!(node.send(request).await.status, 200);
    }
}

#[tokio::test]
async fn one_api_key_leaves_slots_for_others() {
    let node = Node::with(vec![api_key("web"), api_key("other")], 4).await;
    let unfinished = || {
        node.router
            .clone()
            .oneshot(create_request("web", unfinished_body()))
    };
    let mut open = [Box::pin(unfinished()), Box::pin(unfinished())];
    for request in &mut open {
        assert!(futures_util::poll!(request).is_pending());
    }

    let refused = node.call("GET", "/v1/uploads/upl_1").await;
    refused.assert_error(429, "rate_limited");
    assert_eq!(refused.retry_after(), 1);
    let answer = node.call_as("other", "GET", "/v1/uploads/upl_1").await;
    answer.assert_error(404, "not_found");
}

#[tokio::test]
async fn limits_the_lists_that_one_api_key_reads_at_a_time() {
    let node = Node::with(vec![api_key("web"), api_key("other")], 100).await;
    let paths = ["/v1/uploads", "/v1/jobs", "/v1/events"];
    let request = |api_key, path| Box::pin(node.call_as(api_key, "GET", path));
    // The second round needs every slot that the first one took.
    for _ in 0..2 {
        let connections = node.store.take_readers().await;
        let lists = paths.iter().cycle().take(OPEN_LISTS);
        let mut lists: Vec<_> = lists.map(|path| request("web", path)).collect();
        lists.extend(paths.map(|path| request("other", path)));
        let mut upload = request("web", "/v1/uploads/upl_1");
        for request in lists.iter_mut().chain([&mut upload]) {
            assert!(futures_util::poll!(request).is_pending());
        }
        for path in paths {
            let refused = node.call("GET", path).await;
            refused.assert_error(429, "rate_limited");
            assert_eq!(refused.retry_after(), 1);
        }

        drop(connections);
        for list in join_all(lists).await {
            assert_eq!(list.status, 200, "{}", list.body);
        }
        upload.await.assert_error(404, "not_found");
    }
}

#[tokio::test]
async fn frees_the_slot_of_a_request_when_its_answer_is_sent() {
    let node = Node::with(vec![api_key("web")], 1).await;
    for _ in 0..3 {
        let request = create_request("web", upload_request().to_string());
        let response = node.router.clone().oneshot(request).await.unwrap();
        let length = response.headers()["content-length"].clone();
        let mut body = response.into_body().into_data_stream();
        let bytes = body.next().await.unwrap().unwrap();
        assert_eq!(length, bytes.len().to_string());
        assert!(body.next().await.is_none());
        drop(body);
        let refused = node.call("GET", "/v1/uploads/upl_1").await;
        refused.assert_error(503, "unavailable");
        drop(bytes);
        assert_eq!(node.call("GET", "/v1/uploads/upl_1").await.status, 404);
    }
}

#[tokio::test]
async fn gives_up_on_a_slow_body() {
    let node = Node::start().await;
    tokio::time::pause();
    let answer = node.send(create_request("web", unfinished_body())).await;
    answer.assert_error(503, "unavailable");
}

#[tokio::test]
async fn hides_database_failures() {
    let node = Node::start().await;
    node.store.close().await;
    let created = node.create(&upload_request()).await;
    let read = node.call("GET", "/v1/uploads/upl_1").await;
    let checked = node.call("POST", "/v1/uploads/upl_1/check").await;
    let probe = Request::get("/health/ready").body(Body::empty()).unwrap();
    for answer in [created, read, checked, node.send(probe).await] {
        answer.assert_error(503, "unavailable");
        assert_eq!(answer.retry_after(), 1);
        assert!(!answer.body.to_string().contains("pool"));
    }
}

#[tokio::test]
async fn answers_every_failure_as_json() {
    let node = Node::start().await;
    node.call("GET", "/nothing")
        .await
        .assert_error(404, "not_found");
    let answer = node.call("DELETE", "/v1/uploads").await;
    answer.assert_error(405, "method_not_allowed");
    assert_eq!(answer.headers["allow"], "GET,HEAD,POST");
    node.call("POST", "/health/live")
        .await
        .assert_error(405, "method_not_allowed");

    for id in ["upl_1", "a%00b", "%ff"] {
        node.call("GET", &format!("/v1/uploads/{id}"))
            .await
            .assert_error(404, "not_found");
        node.call("POST", &format!("/v1/uploads/{id}/check"))
            .await
            .assert_error(404, "not_found");
        node.call("POST", &format!("/v1/uploads/{id}/download"))
            .await
            .assert_error(404, "not_found");
        node.call("POST", &format!("/v1/jobs/{id}/retry"))
            .await
            .assert_error(404, "not_found");
        node.call("POST", &format!("/v1/events/{id}/redeliver"))
            .await
            .assert_error(404, "not_found");
    }

    for (body, status, code) in [
        ("{".to_owned(), 400, "malformed_json"),
        (String::new(), 400, "malformed_json"),
        (format!("{} x", upload_request()), 400, "malformed_json"),
        (" ".repeat(64 * 1024 + 1), 413, "body_too_large"),
    ] {
        node.send(create_request("web", body))
            .await
            .assert_error(status, code);
    }
    let mut request = create_request("web", upload_request().to_string());
    request.headers_mut().remove("content-type");
    node.send(request)
        .await
        .assert_error(415, "unsupported_media_type");
}

#[tokio::test]
async fn names_the_problem_of_a_request() {
    let node = Node::start().await;
    for (field, value) in [
        ("colour", json!("red")),
        ("recipe", json!(["photo"])),
        ("size", json!(-1)),
        ("size", json!("42")),
        ("key", json!("ann/../cat.png")),
        ("metadata", json!([])),
        ("owner", Value::Null),
    ] {
        let mut request = upload_request();
        request[field] = value;
        let answer = node.create(&request).await;
        answer.assert_error(422, "invalid_request");
        let message = answer.body["error"]["message"].as_str().unwrap();
        assert!(message.contains(field), "{message}");
    }
    let mut request = create_request("web", upload_request().to_string());
    request.headers_mut().remove("idempotency-key");
    let answer = node.send(request).await;
    answer.assert_error(422, "invalid_request");
    assert!(answer.body.to_string().contains("Idempotency-Key"));
}

#[tokio::test]
async fn hides_which_buckets_exist() {
    let node = Node::start().await;
    let mut request = upload_request();
    request["bucket"] = "videos".into();
    let not_allowed = node.create(&request).await;
    request["bucket"] = "music".into();
    let not_configured = node.create(&request).await;
    not_allowed.assert_error(403, "forbidden");
    assert_eq!(not_allowed.body, not_configured.body);
}

#[tokio::test]
async fn limits_an_api_key_to_its_prefixes() {
    let node = Node::start().await;
    let mut request = upload_request();
    request["key"] = "eve/cat.png".into();
    let answer = node
        .send(create_request("limited", request.to_string()))
        .await;
    answer.assert_error(403, "forbidden");

    // The size is checked after the prefix, so this one was allowed.
    request["key"] = "bob/cat.png".into();
    request["size"] = 1001.into();
    let answer = node
        .send(create_request("limited", request.to_string()))
        .await;
    answer.assert_error(422, "file_too_large");
}

#[tokio::test]
async fn applies_the_limits_of_the_bucket() {
    let node = Node::start().await;
    let mut request = upload_request();
    request["content_type"] = "video/mp4".into();
    let answer = node.create(&request).await;
    answer.assert_error(422, "content_type_not_allowed");
}

#[tokio::test]
async fn repeats_a_request_without_an_expired_url() {
    let node = Node::start().await;
    node.record(Duration::from_secs(61)).await;
    let answer = node.create(&upload_request()).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body["id"], "upl_1");
    assert_eq!(answer.body["status"], "pending");
    assert_eq!(answer.body.get("request"), None);
}

#[tokio::test]
async fn repeats_the_requests_for_all_parts() {
    let node = Node::start().await;
    let mut request = upload_request();
    request["multipart"] = true.into();
    node.record_request(request.clone(), Duration::ZERO).await;
    let first = node.create(&request).await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.body.get("request"), None);
    assert_eq!(first.body["multipart"]["part_size"], 40);
    let parts = first.body["multipart"]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    for part in parts {
        assert_eq!(part["method"], "PUT");
        assert_eq!(part["headers"], json!({}));
    }
    assert_eq!(node.create(&request).await.body, first.body);
    let read = node.call("GET", "/v1/uploads/upl_1").await;
    assert_eq!(read.body.get("multipart"), None);
}

#[tokio::test]
async fn aborts_the_multipart_upload_of_a_refused_request() {
    let script = |operation: &str| match operation {
        "HEAD" => (404, ""),
        "POST uploads" => (200, "<UploadId>id</UploadId>"),
        _ => (204, ""),
    };
    let (bucket, requests) = scripted_bucket(Provider::Garage, script).await;
    let full = ApiKey {
        max_waiting_uploads: 0,
        ..api_key("web")
    };
    let node = Node::with_bucket(bucket, vec![full], 10).await;
    let mut request = upload_request();
    request["multipart"] = true.into();
    let answer = node.create(&request).await;
    answer.assert_error(429, "too_many_waiting_uploads");
    let operations = requests.take_operations();
    assert_eq!(operations, ["HEAD", "POST uploads", "DELETE uploadId"]);
}

#[tokio::test]
async fn repeats_a_request_after_a_change_of_limits_and_recipes() {
    for (field, value, code) in [
        ("recipe", json!("photo"), "unknown_recipe"),
        ("size", json!(1001), "file_too_large"),
    ] {
        let node = Node::start().await;
        let mut request = upload_request();
        request[field] = value;
        node.create(&request).await.assert_error(422, code);

        node.record_request(request.clone(), Duration::ZERO).await;
        let answer = node.create(&request).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        assert_eq!(answer.body["id"], "upl_1");
    }
}

#[tokio::test]
async fn refuses_an_idempotency_key_with_a_different_body() {
    let node = Node::start().await;
    node.record(Duration::ZERO).await;
    let mut request = upload_request();
    request["size"] = 43.into();
    let answer = node.create(&request).await;
    answer.assert_error(409, "idempotency_conflict");
}

#[tokio::test]
async fn checks_a_waiting_upload_only_for_its_api_key() {
    let node = Node::start().await;
    node.record(Duration::ZERO).await;
    let path = "/v1/uploads/upl_1/check";
    let answer = node.call_as("limited", "POST", path).await;
    answer.assert_error(404, "not_found");
    assert_eq!(node.call("POST", path).await.status, 202);
}

#[tokio::test]
async fn shows_an_upload_only_to_its_api_key() {
    let node = Node::start().await;
    let event_id = node.record_completed(vec![]).await;
    for (method, path) in [
        ("GET", "/v1/uploads/upl_1".to_owned()),
        ("DELETE", "/v1/uploads/upl_1".to_owned()),
        ("POST", "/v1/uploads/upl_1/check".to_owned()),
        ("POST", "/v1/uploads/upl_1/download".to_owned()),
        ("POST", format!("/v1/events/{event_id}/redeliver")),
    ] {
        let answer = node.call_as("limited", method, &path).await;
        answer.assert_error(404, "not_found");
    }
}

#[tokio::test]
async fn describes_a_completed_upload() {
    let node = Node::start().await;
    let event_id = node.record_completed(vec![]).await;
    let mut answer = node.call("GET", "/v1/uploads/upl_1").await;
    assert_eq!(answer.status, 200);
    for time in ["created_at", "expires_at", "finished_at"] {
        let text = answer.body[time].take();
        text.as_str().unwrap().parse::<Timestamp>().unwrap();
    }
    answer.body["events"][0]["created_at"].take();
    assert_eq!(
        answer.body,
        json!({
            "id": "upl_1",
            "status": "completed",
            "bucket": "photos",
            "key": "ann/cat.png",
            "content_type": "image/png",
            "size": 42,
            "checksum_sha256": null,
            "owner": "ann",
            "external_id": null,
            "recipe": null,
            "metadata": { "album": "été\0" },
            "created_at": null,
            "expires_at": null,
            "finished_at": null,
            "deleted_at": null,
            "file": {
                "size": 42,
                "content_type": "image/png",
                "checksum_sha256": null,
                "version": { "etag": "\"1\"", "version_id": null },
                "media": null,
            },
            "rejection": null,
            "jobs": [],
            "events": [{
                "id": event_id,
                "type": "upload.completed",
                "status": "pending",
                "tries": 0,
                "last_error": null,
                "created_at": null,
            }],
        })
    );
    // The request is done, so repeating it offers no URL.
    let repeated = node.create(&upload_request()).await;
    assert_eq!(repeated.status, 200);
    assert_eq!(repeated.body["status"], "completed");
    assert_eq!(repeated.body.get("request"), None);
}

#[tokio::test]
async fn accepts_a_check_and_a_redelivery() {
    let node = Node::start().await;
    let event_id = node.record_completed(vec![]).await;
    let answer = node.call("POST", "/v1/uploads/upl_1/check").await;
    assert_eq!(answer.status, 202);
    assert_eq!(answer.body["status"], "completed");
    assert_eq!(answer.body.get("events"), None);

    let answer = node
        .call("POST", &format!("/v1/events/{event_id}/redeliver"))
        .await;
    assert_eq!(answer.status, 202);
    assert_eq!(answer.body["id"], event_id.as_str());
    assert_eq!(answer.body["status"], "pending");
}

#[tokio::test]
async fn retries_only_a_failed_job_of_the_api_key() {
    let node = Node::start().await;
    let job = NewJob {
        id: "job_1".to_owned(),
        ..new_job("web")
    };
    node.record_completed(vec![job]).await;
    let path = "/v1/jobs/job_1/retry";
    let answer = node.call("POST", path).await;
    answer.assert_error(409, "job_not_failed");

    let jobs = node.store.take_jobs("photos", JobClass::Image, 1, LEASE);
    let error = JobError {
        code: "invalid_file".to_owned(),
        message: "the file is damaged".to_owned(),
    };
    let lease = &jobs.await.unwrap()[0].lease;
    let is_recorded = node.store.finish_job(lease, Err(error), None, job_events);
    assert!(is_recorded.await.unwrap());
    let mut read = node.call("GET", "/v1/uploads/upl_1").await.body;
    assert!(read["jobs"][0]["finished_at"].take().is_string());
    assert_eq!(
        read["jobs"],
        json!([{
            "id": "job_1",
            "name": "web",
            "kind": "convert",
            "status": "failed",
            "attempts": 1,
            "outputs": [],
            "error": { "code": "invalid_file", "message": "the file is damaged" },
            "finished_at": null,
        }])
    );

    let answer = node.call_as("limited", "POST", path).await;
    answer.assert_error(404, "not_found");
    let answer = node.call("POST", path).await;
    assert_eq!(answer.status, 202);
    assert_eq!(answer.body["id"], "job_1");
    assert_eq!(answer.body["status"], "pending");
    assert_eq!(answer.body["attempts"], 0);
}

#[tokio::test]
async fn lists_items_as_the_other_answers_show_them() {
    let node = Node::start().await;
    let job = NewJob {
        id: "job_1".to_owned(),
        ..new_job("web")
    };
    node.record_completed(vec![job]).await;
    let mut read = node.call("GET", "/v1/uploads/upl_1").await.body;
    let mut take = |name| {
        let mut items = read.as_object_mut().unwrap().remove(name).unwrap();
        items[0]["upload_id"] = json!("upl_1");
        items
    };
    let (jobs, events) = (take("jobs"), take("events"));
    for (path, name, items) in [
        ("/v1/uploads", "uploads", json!([read])),
        ("/v1/jobs", "jobs", jobs),
        ("/v1/events", "events", events),
    ] {
        let answer = node.call("GET", path).await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body, json!({ name: items, "next_cursor": null }));
        let answer = node.call_as("limited", "GET", path).await;
        assert_eq!(answer.body, json!({ name: [], "next_cursor": null }));
    }
}

#[tokio::test]
async fn passes_each_filter_on() {
    let node = Node::start().await;
    node.record_completed(vec![new_job("web")]).await;
    for (path, name) in [
        ("/v1/uploads?status=completed", "uploads"),
        ("/v1/uploads?bucket=photos&owner=ann", "uploads"),
        ("/v1/jobs?status=pending", "jobs"),
        ("/v1/jobs?bucket=photos&upload_id=upl_1", "jobs"),
        ("/v1/events?status=pending", "events"),
        ("/v1/events?type=upload.completed&upload_id=upl_1", "events"),
    ] {
        let answer = node.call("GET", path).await;
        assert_eq!(answer.body[name].as_array().unwrap().len(), 1, "{path}");
    }
    for (path, name) in [
        ("/v1/uploads?status=pending", "uploads"),
        ("/v1/uploads?bucket=videos", "uploads"),
        ("/v1/uploads?owner=bob", "uploads"),
        ("/v1/uploads?external_id=7", "uploads"),
        ("/v1/jobs?status=failed", "jobs"),
        ("/v1/jobs?bucket=videos", "jobs"),
        ("/v1/jobs?upload_id=upl_2", "jobs"),
        ("/v1/events?status=failed", "events"),
        ("/v1/events?type=file.ready", "events"),
        ("/v1/events?upload_id=upl_2", "events"),
    ] {
        let answer = node.call("GET", path).await;
        let expected = json!({ name: [], "next_cursor": null });
        assert_eq!(answer.body, expected, "{path}");
    }
}

#[tokio::test]
async fn follows_the_cursor_to_the_next_page() {
    let node = Node::start().await;
    let mut ids = Vec::new();
    for number in 0..51 {
        let upload = new_upload(&number.to_string());
        ids.push(json!(upload.id));
        node.store.create_upload(upload, NO_LIMITS).await.unwrap();
    }
    ids.reverse();
    let ids_of = |answer: &Answer| -> Vec<Value> {
        let uploads = answer.body["uploads"].as_array().unwrap();
        uploads.iter().map(|upload| upload["id"].clone()).collect()
    };
    let first = node.call("GET", "/v1/uploads").await;
    assert_eq!(ids_of(&first), ids[..50], "the default limit");
    let cursor = first.body["next_cursor"].as_str().unwrap();
    let path = format!("/v1/uploads?limit=100&cursor={cursor}");
    let second = node.call("GET", &path).await;
    assert_eq!(ids_of(&second), ids[50..]);
    assert_eq!(second.body["next_cursor"], Value::Null);

    // It names a row of another API key, but shows nothing of it.
    let answer = node.call_as("limited", "GET", &path).await;
    assert_eq!(answer.body, json!({ "uploads": [], "next_cursor": null }));
    let path = format!("/v1/jobs?cursor={cursor}");
    let answer = node.call("GET", &path).await;
    answer.assert_error(400, "invalid_cursor");
}

#[tokio::test]
async fn names_the_problem_of_a_request_for_a_list() {
    let node = Node::start().await;
    for (path, name) in [
        ("/v1/uploads?colour=red", "colour"),
        ("/v1/uploads?upload_id=upl_1", "upload_id"),
        ("/v1/uploads?owner=ann&owner=bob", "owner"),
        ("/v1/uploads?status=failed", "status"),
        ("/v1/uploads?status=", "status"),
        ("/v1/uploads?owner=", "owner"),
        ("/v1/uploads?external_id=a%00b", "external_id"),
        ("/v1/uploads?limit=0", "limit"),
        ("/v1/uploads?limit=101", "limit"),
        ("/v1/uploads?limit=-1", "limit"),
        ("/v1/uploads?limit=ten", "limit"),
        ("/v1/jobs?status=rejected", "status"),
        ("/v1/jobs?bucket=a%0Ab", "bucket"),
        ("/v1/jobs?upload_id=%00", "upload_id"),
        ("/v1/jobs?owner=ann", "owner"),
        ("/v1/events?type=upload.lost", "type"),
        ("/v1/events?upload_id=", "upload_id"),
        ("/v1/events?bucket=photos", "bucket"),
    ] {
        let answer = node.call("GET", path).await;
        answer.assert_error(422, "invalid_request");
        let message = answer.body["error"]["message"].as_str().unwrap();
        assert!(message.contains(name), "{message}");
    }
    for path in ["/v1/uploads", "/v1/jobs", "/v1/events"] {
        for cursor in ["", "1", "upl_1", "%00"] {
            let answer = node.call("GET", &format!("{path}?cursor={cursor}")).await;
            answer.assert_error(400, "invalid_cursor");
        }
    }
}

#[tokio::test]
async fn cancels_a_waiting_upload() {
    let node = Node::start().await;
    node.record(Duration::ZERO).await;
    let answer = node.call("DELETE", "/v1/uploads/upl_1").await;
    assert_eq!(answer.status, 202);
    assert_eq!(answer.body["status"], "rejected");
    assert_eq!(answer.body["rejection"]["code"], "cancelled");
    assert!(answer.body["deleted_at"].is_string());

    let repeated = node.create(&upload_request()).await;
    assert_eq!(repeated.status, 200);
    assert_eq!(repeated.body["status"], "rejected");
    assert_eq!(repeated.body.get("request"), None);
}

/// Only its parts are deleted: the file at the key can be that of somebody else.
#[tokio::test]
async fn aborts_the_multipart_upload_of_an_expired_one() {
    let (bucket, requests) = scripted_bucket(Provider::Garage, |_| (503, "")).await;
    let node = Node::with_bucket(bucket, vec![api_key("web")], 10).await;
    let upload = NewUpload {
        multipart: Some(Multipart {
            id: "id".to_owned(),
            part_size: 42,
        }),
        ..new_upload("a.png")
    };
    let path = format!("/v1/uploads/{}", upload.id);
    node.store.create_upload(upload, NO_LIMITS).await.unwrap();
    let checks = node
        .store
        .take_checks_for(CheckReason::Schedule, "photos", 1, LEASE);
    let check = checks.await.unwrap().pop().unwrap();
    let event = upload_event(EventType::UploadExpired, &check.item);
    let expired = node.store.expire_upload(&check.lease, event);
    assert!(expired.await.unwrap());

    // The bucket fails each time, so it is worth repeating.
    for _ in 0..2 {
        let answer = node.call("DELETE", &path).await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body["rejection"]["code"], "cancelled");
        assert_eq!(requests.take_operations(), ["DELETE uploadId"]);
    }
}

#[tokio::test]
async fn deletes_a_completed_upload() {
    let node = Node::start().await;
    let job = NewJob {
        id: "job_1".to_owned(),
        ..new_job("web")
    };
    node.record_completed(vec![job]).await;
    let path = "/v1/uploads/upl_1";
    let answer = node.call("DELETE", path).await;
    assert_eq!(answer.status, 202);
    assert_eq!(answer.body["status"], "completed");
    let deleted_at = &answer.body["deleted_at"];
    assert!(deleted_at.is_string());
    let retried = node.call("POST", "/v1/jobs/job_1/retry").await;
    retried.assert_error(409, "upload_deleted");
    let checked = node.call("POST", &format!("{path}/check")).await;
    assert_eq!(checked.status, 202);

    let repeated = node.call("DELETE", path).await;
    assert_eq!(repeated.status, 202);
    assert_eq!(repeated.body["deleted_at"], *deleted_at);
    let taken = node.store.take_deletions("photos", 1, LEASE).await;
    let lease = &taken.unwrap()[0].lease;
    let ended = node.store.end_deletion(lease, None, None, LEASE);
    ended.await.unwrap();
    let repeated = node.call("DELETE", path).await;
    assert_eq!(repeated.status, 200);
    assert_eq!(repeated.body["deleted_at"], *deleted_at);
}

/// The bucket of these tests cannot be reached, so an answer proves that signing needs no request.
#[tokio::test]
async fn presigns_a_download_of_a_completed_file() {
    let node = Node::start().await;
    node.record_completed(vec![]).await;
    let before = Timestamp::now();
    let answer = node.call("POST", "/v1/uploads/upl_1/download").await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let body = answer.body.as_object().unwrap();
    assert_eq!(body.keys().collect::<Vec<_>>(), ["expires_at", "url"]);
    let expires_at: Timestamp = body["expires_at"].as_str().unwrap().parse().unwrap();
    let lifetime = expires_at.duration_since(before).as_secs();
    assert!((298..=300).contains(&lifetime), "{lifetime}");
    let url = body["url"].as_str().unwrap();
    let start = "http://bucket.invalid/files/ann/cat.png?X-Amz-Algorithm=AWS4-HMAC-SHA256&";
    assert!(url.starts_with(start), "{url}");
    assert!(url.contains("&X-Amz-Expires=300&"), "{url}");
    assert!(!url.contains("response-"), "{url}");

    let request = json!({
        "lifetime_seconds": 600,
        "filename": "Cat.png",
        "content_type": "image/png",
        "cache_control": "no-store",
    });
    let answer = node.download(&request).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let url = answer.body["url"].as_str().unwrap();
    let query = "&X-Amz-Expires=600&X-Amz-SignedHeaders=host&response-cache-control=no-store\
                 &response-content-disposition=attachment%3B%20filename%3D%22Cat.png%22\
                 &response-content-type=image%2Fpng&X-Amz-Signature=";
    assert!(url.contains(query), "{url}");
}

#[tokio::test]
async fn names_the_problem_of_a_request_for_a_download() {
    let node = Node::start().await;
    node.record_completed(vec![]).await;
    for (field, value) in [
        ("colour", json!("red")),
        ("key", json!("ann/cat.png")),
        ("lifetime_seconds", json!(0)),
        ("lifetime_seconds", json!(601)),
        ("lifetime_seconds", json!(-1)),
        ("lifetime_seconds", json!(u64::MAX)),
        ("disposition", json!("attachment; filename=a")),
        ("filename", json!("a\r\nb")),
        ("content_type", json!("html")),
        ("cache_control", json!("a\nb")),
        ("output_key", json!(1)),
    ] {
        let answer = node.download(&json!({ field: value })).await;
        answer.assert_error(422, "invalid_request");
        let message = answer.body["error"]["message"].as_str().unwrap();
        assert!(message.contains(field), "{message}");
    }
}

#[tokio::test]
async fn refuses_a_download_of_an_upload_that_is_not_completed() {
    let download = "/v1/uploads/upl_1/download";
    for ending in [None, Some("cancelled"), Some("expired"), Some("rejected")] {
        let node = Node::start().await;
        let upload = node.record(Duration::ZERO).await;
        if ending == Some("cancelled") {
            node.call("DELETE", "/v1/uploads/upl_1").await;
        } else if let Some(ending) = ending {
            let checks = node
                .store
                .take_checks_for(CheckReason::Schedule, "photos", 1, LEASE);
            let lease = &checks.await.unwrap()[0].lease;
            let is_recorded = if ending == "expired" {
                let event = upload_event(EventType::UploadExpired, &upload);
                node.store.expire_upload(lease, event).await
            } else {
                let event = upload_event(EventType::UploadRejected, &upload);
                let rejection = Rejection {
                    code: "size_mismatch".to_owned(),
                    message: "too large".to_owned(),
                };
                node.store
                    .reject_upload(lease, &rejection, false, event)
                    .await
            };
            assert!(is_recorded.unwrap());
        }
        let answer = node.call("POST", download).await;
        answer.assert_error(409, "upload_not_completed");
        let answer = node.download(&json!({ "output_key": "x" })).await;
        answer.assert_error(409, "upload_not_completed");
    }
}

#[tokio::test]
async fn refuses_a_download_of_a_deleted_upload() {
    let node = Node::start().await;
    node.record_completed(vec![]).await;
    node.call("DELETE", "/v1/uploads/upl_1").await;
    let answer = node.call("POST", "/v1/uploads/upl_1/download").await;
    answer.assert_error(409, "upload_deleted");
}

#[tokio::test]
async fn presigns_only_the_recorded_outputs_of_completed_jobs() {
    let node = Node::start().await;
    node.record_completed(vec![new_job("web"), new_job("stream"), new_job("large")])
        .await;
    let output = |name: &str| Output {
        key: format!("ann/cat.png.outputs/{name}"),
        content_type: "image/webp".to_owned(),
        size: 7,
        width: None,
        height: None,
        duration_seconds: None,
    };
    let jobs = node.store.take_jobs("photos", JobClass::Image, 3, LEASE);
    for job in jobs.await.unwrap() {
        let result = match &*job.item.name {
            "web" => Ok(vec![output("web/file.webp")]),
            "stream" => Ok(vec![output("stream/720.m3u8")]),
            _ => Err(JobError {
                code: "conversion_failed".to_owned(),
                message: "too slow".to_owned(),
            }),
        };
        let finished = node.store.finish_job(&job.lease, result, None, job_events);
        assert!(finished.await.unwrap());
    }

    for name in ["web/file.webp", "stream/720.m3u8"] {
        let key = format!("ann/cat.png.outputs/{name}");
        let answer = node.download(&json!({ "output_key": key })).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        let url = answer.body["url"].as_str().unwrap();
        let start = format!("http://bucket.invalid/files/{key}?");
        assert!(url.starts_with(&start), "{url}");
    }
    for key in [
        "ann/cat.png",
        "ann/cat.png.outputs/",
        // Of a job that failed, and a file that the database does not know.
        "ann/cat.png.outputs/large/file.webp",
        "ann/cat.png.outputs/stream/720_00000.m4s",
        "ann/cat.png.outputs/../dog.png",
        "ann/cat.png.outputs/web%2Ffile.webp",
    ] {
        let answer = node.download(&json!({ "output_key": key })).await;
        answer.assert_error(422, "unknown_output");
    }
}

#[tokio::test]
async fn limits_downloads_to_what_the_api_key_may_use_now() {
    let other_bucket = ApiKey {
        buckets: ["videos".to_owned()].into(),
        ..api_key("web")
    };
    let other_prefix = ApiKey {
        key_prefixes: vec!["bob/".to_owned()],
        ..api_key("web")
    };
    for (api_key, is_allowed) in [
        (other_bucket, false),
        (other_prefix, false),
        (api_key("web"), true),
    ] {
        let node = Node::with(vec![api_key], 10).await;
        node.record_completed(vec![]).await;
        let answer = node.call("POST", "/v1/uploads/upl_1/download").await;
        if is_allowed {
            assert_eq!(answer.status, 200);
        } else {
            answer.assert_error(403, "forbidden");
        }
    }
}

/// Has the event token `event-token` for `photos`, and none for `videos`.
async fn node_with_event_token() -> Node {
    let config = BucketConfig {
        event_token_sha256: Some(Sha256::digest("event-token").into()),
        ..bucket_config(Provider::Seaweedfs, "http://bucket.invalid")
    };
    let photos = Bucket::new(config, reqwest::Client::new());
    Node::with_bucket(photos, vec![api_key("web")], 10).await
}

fn bucket_event(path: &str, authorization: &str, body: impl Into<Body>) -> Request<Body> {
    Request::post(format!("/v1/bucket-events/{path}"))
        .header("authorization", authorization)
        .body(body.into())
        .unwrap()
}

fn stored(keys: impl IntoIterator<Item = String>) -> String {
    let records = keys
        .into_iter()
        .map(|key| json!({ "eventName": "ObjectCreated:Put", "s3": { "object": { "key": key } } }));
    json!({ "Records": records.collect::<Vec<_>>() }).to_string()
}

#[tokio::test]
async fn a_bucket_event_starts_the_check_of_its_upload() {
    let node = node_with_event_token().await;
    node.record(Duration::ZERO).await;
    let take = || {
        node.store
            .take_checks_for(CheckReason::Signal, "photos", 10, LEASE)
    };
    for (key, count) in [
        ("ann/dog.png", 0),
        ("ann/cat.png\0", 0),
        ("ann/cat.png", 1),
        ("ann/cat.png", 0),
    ] {
        let body = stored([key.to_owned()]);
        let request = bucket_event("photos", "Bearer event-token", body);
        let answer = node.send(request).await;
        assert_eq!((answer.status.as_u16(), answer.body), (200, json!({})));
        assert_eq!(take().await.unwrap().len(), count, "{key}");
    }
}

#[tokio::test]
async fn takes_the_event_token_from_each_place() {
    let node = node_with_event_token().await;
    let basic = |user: &str| format!("Basic {}", BASE64_STANDARD.encode(user));
    for (path, authorization) in [
        ("photos", "Bearer event-token"),
        ("photos", &basic("sns:event-token")),
        ("photos", &basic(":event-token")),
        ("photos?token=event-token", ""),
        ("photos?a=1&token=event%2Dtoken", "Bearer token-of-google"),
    ] {
        let answer = node.send(bucket_event(path, authorization, "[]")).await;
        assert_eq!(answer.status, 200, "{path} {authorization}");
    }
}

#[tokio::test]
async fn does_not_tell_a_sender_which_buckets_accept_events() {
    let node = node_with_event_token().await;
    for alias in ["photos", "videos", "unknown"] {
        for authorization in ["", "Bearer", "Digest event-token", "Basic event-token"] {
            let request = bucket_event(alias, authorization, unfinished_body());
            let answer = node.send(request).await;
            answer.assert_error(401, "unauthorized");
            let challenge = &answer.headers["www-authenticate"];
            assert_eq!(challenge, "Basic realm=\"bucket events\"");
        }
    }

    let wrong = [
        ("photos", "Bearer web-secret"),
        ("photos", "Bearer "),
        ("photos?token=other", "Bearer event-token"),
        ("videos", "Bearer event-token"),
        ("unknown", "Bearer event-token"),
    ];
    let mut bodies = vec![];
    for (path, authorization) in wrong {
        let request = bucket_event(path, authorization, unfinished_body());
        let answer = node.send(request).await;
        answer.assert_error(404, "not_found");
        bodies.push(answer.body);
    }
    bodies.dedup();
    assert_eq!(bodies.len(), 1);
}

#[tokio::test]
async fn limits_bucket_events() {
    let node = node_with_event_token().await;
    let send = |body: String| node.send(bucket_event("photos", "Bearer event-token", body));
    let keys = |count: usize| (0..count).map(|number| number.to_string());
    assert_eq!(send(stored(keys(1000))).await.status, 200);
    let too_many = send(stored(keys(1001))).await;
    too_many.assert_error(413, "body_too_large");
    let spaces = |count| " ".repeat(count) + "[]";
    assert_eq!(send(spaces(256 * 1024 - 2)).await.status, 200);
    let too_large = send(spaces(256 * 1024 - 1)).await;
    too_large.assert_error(413, "body_too_large");
    send("{}".to_owned())
        .await
        .assert_error(400, "unknown_event");

    let busy = Node::with(vec![], 0).await;
    let request = bucket_event("photos", "Bearer event-token", "[]");
    busy.send(request).await.assert_error(503, "unavailable");
}

#[tokio::test]
async fn senders_of_bucket_events_leave_slots_for_the_api() {
    let node = node_with_event_token().await;
    let send = |body: Body| {
        let request = bucket_event("photos", "Bearer event-token", body);
        node.router.clone().oneshot(request)
    };
    let mut open: Vec<_> = (0..5).map(|_| Box::pin(send(unfinished_body()))).collect();
    for request in &mut open {
        assert!(futures_util::poll!(request).is_pending());
    }
    let refused = node
        .send(bucket_event("photos", "Bearer event-token", "[]"))
        .await;
    refused.assert_error(429, "rate_limited");
    assert_eq!(refused.retry_after(), 1);
    let answer = node.call("GET", "/v1/uploads/upl_1").await;
    answer.assert_error(404, "not_found");
}

#[tokio::test]
async fn answers_the_handshake_of_event_grid() {
    let node = node_with_event_token().await;
    let validation = json!([{
        "eventType": "Microsoft.EventGrid.SubscriptionValidationEvent",
        "data": { "validationCode": "512d38b6" },
    }]);
    let request = bucket_event("photos?token=event-token", "", validation.to_string());
    let answer = node.send(request).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, json!({ "validationResponse": "512d38b6" }));
}
