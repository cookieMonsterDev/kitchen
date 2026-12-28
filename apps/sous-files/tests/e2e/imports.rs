//! Files that were in the bucket before sous-files knew them. No import may change or delete one.

use std::time::Duration;

use futures_util::future::join_all;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    fixtures::TRANSPARENT_PNG,
    processing::THUMBNAIL,
    support::{
        AZURITE, Bucket, COMPLETION_EVENTS, Database, GARAGE, JOB_EVENTS, SEAWEEDFS, ServerConfig,
        WebhookReceiver, is_image_tested, start_server, text, unique_key, upload_request,
    },
};

const FILE: &[u8] = b"hello";

const BUCKETS: [&Bucket; 3] = [&SEAWEEDFS, &GARAGE, &AZURITE];

fn import_request(bucket: &Bucket, key: &str) -> Value {
    json!({ "bucket": bucket.alias, "key": key, "owner": "ann" })
}

/// Everything that shows whether somebody touched a stored file.
#[derive(Debug, PartialEq)]
struct Snapshot {
    file: (String, Vec<u8>),
    headers: Vec<Option<String>>,
}

async fn snapshot(bucket: &Bucket, key: &str) -> Snapshot {
    let headers: HeaderMap = bucket.head(key).await.expect("the file is stored");
    let header = |name| headers.get(name).map(|value| format!("{value:?}"));
    Snapshot {
        file: bucket.get(key).await,
        headers: ["etag", "last-modified"].map(header).into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn a_refused_import_leaves_the_file_as_it_was() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let options = "max_file_bytes = 1000\ncontent_types = [\"image/*\", \"text/*\"]";
    let mut config = ServerConfig::new(&database, &receiver)
        // Whatever waits for a file or its deletion would be done at once.
        .set("UPLOAD_URL_LIFETIME_SECONDS", 1)
        .set("UPLOAD_GRACE_SECONDS", 1)
        .set("FIRST_CHECK_SECONDS", 1);
    for bucket in BUCKETS {
        config = config.bucket(bucket.alias, bucket, options);
    }
    let server = config.start().await;
    let client = server.client();
    let mut stored = Vec::new();
    for bucket in BUCKETS {
        for (content_type, file, field, value, code) in [
            (
                "text/html",
                FILE,
                "content_type",
                "text/plain",
                "content_type_mismatch",
            ),
            (
                "image/png",
                b"%PDF-1.7",
                "external_id",
                "7",
                "content_mismatch",
            ),
            (
                "text/plain",
                &[b'a'; 1001],
                "external_id",
                "7",
                "file_too_large",
            ),
            (
                "video/mp4",
                FILE,
                "external_id",
                "7",
                "content_type_not_allowed",
            ),
            ("text/plain", FILE, "recipe", "photo", "unknown_recipe"),
        ] {
            let key = unique_key("file");
            bucket.put(&key, content_type, file).await;
            let before = snapshot(bucket, &key).await;
            let mut request = import_request(bucket, &key);
            request[field] = json!(value);
            // A client repeats what fails.
            for _ in 0..2 {
                let answer = client.import(&key, &request).await;
                answer.expect_error(422, code);
            }
            stored.push((bucket, key, before));
        }

        let key = unique_key("missing.txt");
        let answer = client.import(&key, &import_request(bucket, &key)).await;
        answer.expect_error(422, "file_not_found");
        assert!(bucket.head(&key).await.is_none());

        // Its jobs could overwrite this one, and a deletion would remove it.
        let key = unique_key("file.txt");
        let neighbour = format!("{key}.outputs/small/50.webp");
        for key in [&key, &neighbour] {
            bucket.put(key, "text/plain", FILE).await;
        }
        let answer = client.import(&key, &import_request(bucket, &key)).await;
        answer.expect_error(409, "outputs_exist");
        for key in [key, neighbour] {
            let before = snapshot(bucket, &key).await;
            stored.push((bucket, key, before));
        }
    }
    sleep(Duration::from_secs(3)).await;
    server.stop();
    for (bucket, key, before) in &stored {
        assert_eq!(&snapshot(bucket, key).await, before, "{}", bucket.alias);
        bucket.delete(key).await;
    }
    assert!(receiver.received().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn imports_a_file_only_once_and_leaves_it_as_it_was() {
    let (_database, receiver, server) = start_server().await;
    let client = server.client();
    for bucket in BUCKETS {
        let key = unique_key("Größe 1+2 猫.txt");
        bucket.put(&key, "text/plain", FILE).await;
        let before = snapshot(bucket, &key).await;
        let mut request = import_request(bucket, &key);
        request["external_id"] = json!("7");
        request["metadata"] = json!({ "album": 1 });

        let first = format!("first-{}", bucket.alias);
        let imported = client.import(&first, &request).await.expect(201);
        let id = text(&imported["id"]);
        let read = client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
        for field in ["status", "file", "finished_at", "jobs", "size"] {
            assert_eq!(imported[field], read[field], "{field}");
        }
        assert_eq!(read["status"], "completed");
        assert_eq!(read["external_id"], "7");
        assert_eq!(read["content_type"], "text/plain");
        assert_eq!(read["file"]["size"], FILE.len());
        let etag = bucket.etag(&key).await;
        assert_eq!(read["file"]["version"]["etag"], etag);
        let event = receiver.first_try(id, "upload.completed").await.event;
        assert_eq!(event["data"]["file"], read["file"]);

        // The client did not get the answer.
        let repeated = client.import(&first, &request).await.expect(200);
        assert_eq!(repeated["id"], id);
        let other = import_request(bucket, &key);
        let conflict = client.import(&first, &other).await;
        conflict.expect_error(409, "idempotency_conflict");
        // Somebody else wants the same file, also as another type.
        let second = format!("second-{}", bucket.alias);
        let taken = client.import(&second, &request).await;
        taken.expect_error(409, "key_taken");
        request["content_type"] = json!("text/html");
        let taken = client.import(&second, &request).await;
        taken.expect_error(409, "key_taken");
        client.check(id).await.expect(202);
        assert_eq!(snapshot(bucket, &key).await, before);

        // Only this may remove it.
        client.delete(id).await.expect(202);
        client.wait_until_deleted(id).await;
        assert!(bucket.head(&key).await.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn simultaneous_imports_on_two_nodes_give_one_upload() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver);
    let nodes = [config.clone().start().await, config.start().await];
    let clients = nodes.each_ref().map(|node| node.client());
    for bucket in BUCKETS {
        for is_repeated in [true, false] {
            let key = unique_key("file.txt");
            bucket.put(&key, "text/plain", FILE).await;
            let before = snapshot(bucket, &key).await;
            let request = import_request(bucket, &key);
            let answers = join_all((0..8).map(async |number| {
                let idempotency_key = if is_repeated {
                    key.replace('/', "-")
                } else {
                    format!("{}-{number}", key.replace('/', "-"))
                };
                clients[number % 2].import(&idempotency_key, &request).await
            }))
            .await;
            let outcomes: Vec<_> = answers.iter().map(|answer| answer.outcome()).collect();
            let count = |wanted| outcomes.iter().filter(|it| *it == wanted).count();
            let others = if is_repeated { "200" } else { "409 key_taken" };
            let counts = (count("201"), count(others));
            assert_eq!(counts, (1, 7), "{}: {outcomes:?}", bucket.alias);
            assert_eq!(snapshot(bucket, &key).await, before);
            bucket.delete(&key).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn a_crash_during_an_import_leaves_the_file_as_it_was() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver)
        .set("LEASE_SECONDS", 1)
        .set("UPLOAD_URL_LIFETIME_SECONDS", 1)
        .set("UPLOAD_GRACE_SECONDS", 1);
    let mut requests = Vec::new();
    for bucket in BUCKETS {
        let key = unique_key("cat.png");
        bucket.put(&key, "image/png", TRANSPARENT_PNG.file).await;
        let before = snapshot(bucket, &key).await;
        requests.push((bucket, key, before));
    }
    // From before the first request to the bucket until after the answer.
    for milliseconds in [0, 3, 6, 12, 25, 50, 200] {
        let server = config.clone().start().await;
        let client = server.client();
        let imports: Vec<_> = requests
            .iter()
            .map(|(bucket, key, _)| {
                let request = import_request(bucket, key);
                let (client, key) = (client.clone(), key.clone());
                // Its panic for a lost answer is not that of the test.
                tokio::spawn(async move { client.import(&key, &request).await })
            })
            .collect();
        sleep(Duration::from_millis(milliseconds)).await;
        server.kill();
        join_all(imports).await;
        for (bucket, key, before) in &requests {
            assert_eq!(&snapshot(bucket, key).await, before, "{}", bucket.alias);
        }
    }

    let server = config.start().await;
    let client = server.client();
    for (bucket, key, before) in &requests {
        let answer = client.import(key, &import_request(bucket, key)).await;
        assert!([200, 201].contains(&answer.status()), "{}", answer.status());
        let status = answer.status();
        let id = text(&answer.expect(status)["id"]).to_owned();
        client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
        assert_eq!(&snapshot(bucket, key).await, before, "{}", bucket.alias);
        bucket.delete(key).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn refuses_a_key_that_an_upload_waits_for() {
    let (_database, _receiver, server) = start_server().await;
    let client = server.client();
    let mut upload = upload_request(FILE);
    let key = text(&upload["key"]).to_owned();
    client.create_new(&upload).await;
    SEAWEEDFS.put(&key, "text/plain", FILE).await;
    let import = client.import(&key, &import_request(&SEAWEEDFS, &key)).await;
    import.expect_error(409, "key_taken");

    // The other way round.
    let key = unique_key("file.txt");
    SEAWEEDFS.put(&key, "text/plain", FILE).await;
    let imported = client.import(&key, &import_request(&SEAWEEDFS, &key)).await;
    imported.expect(201);
    upload["key"] = json!(key);
    let created = client.create("second", &upload).await;
    created.expect_error(409, "key_taken");
    assert_eq!(SEAWEEDFS.get(&key).await.1, FILE);
}

/// Tools that copy files often store them without a type.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn takes_the_type_from_the_request_when_the_bucket_knows_none() {
    let (_database, _receiver, server) = start_server().await;
    let client = server.client();
    for bucket in BUCKETS {
        for stored_type in ["application/octet-stream", "binary/octet-stream"] {
            // SeaweedFS guesses the type of a name with an extension.
            let key = unique_key("cat");
            bucket.put(&key, stored_type, TRANSPARENT_PNG.file).await;
            let mut request = import_request(bucket, &key);
            request["content_type"] = json!("application/pdf");
            let answer = client.import(&key, &request).await;
            answer.expect_error(422, "content_mismatch");

            request["content_type"] = json!("image/png");
            let imported = client.import(&key, &request).await.expect(201);
            assert_eq!(imported["file"]["content_type"], "image/png");
            bucket.delete(&key).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn processes_a_file_that_was_in_the_bucket_before() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", THUMBNAIL)
        .start()
        .await;
    let client = server.client();
    for bucket in BUCKETS {
        let key = unique_key("cat.png");
        bucket.put(&key, "image/png", TRANSPARENT_PNG.file).await;
        let before = snapshot(bucket, &key).await;
        let imported = client.import(&key, &import_request(bucket, &key)).await;
        let imported = imported.expect(201);
        assert_eq!(imported["recipe"], "photo");
        assert_eq!(imported["jobs"][0]["name"], "small");
        let id = text(&imported["id"]);
        let read = client.wait_until_delivered(id, &JOB_EVENTS).await;
        let job = &read["jobs"][0];
        assert_eq!(job["id"], imported["jobs"][0]["id"]);
        assert_eq!(job["status"], "completed");
        let outputs = job["outputs"].as_array().unwrap();
        assert_eq!(outputs.len(), 2);
        for output in outputs {
            assert_eq!(bucket.get(text(&output["key"])).await.0, "image/webp");
        }
        assert_eq!(snapshot(bucket, &key).await, before);
    }
}
