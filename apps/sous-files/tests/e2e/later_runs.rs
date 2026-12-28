//! Recipes that run on a file whose upload has completed before.

use serde_json::{Value, json};

use crate::{
    fixtures::TRANSPARENT_PNG,
    outages::seaweedfs_gate,
    processing::THUMBNAIL,
    support::{
        AZURITE, COMPLETION_EVENTS, Database, GARAGE, JOB_EVENTS, SEAWEEDFS, ServerConfig,
        WebhookReceiver, is_image_tested, text,
    },
};

fn output_keys(job: &Value) -> Vec<&str> {
    let outputs = job["outputs"].as_array().unwrap();
    outputs.iter().map(|output| text(&output["key"])).collect()
}

/// Runs the recipe `photo` again after its sizes have changed, and then a new recipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn processes_a_completed_upload_again() {
    const LATER: &str = r#"
        [[recipe]]
        name = "photo"
        match = ["image/*"]

        [[recipe.job]]
        name = "small"
        kind = "thumbnail"
        format = "webp"
        sizes = [60, 100]
        fit = "cover"

        [[recipe]]
        name = "details"

        [[recipe.job]]
        name = "large"
        kind = "thumbnail"
        format = "jpeg"
        sizes = [200]
    "#;
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &receiver);
    let server = config.clone().set("RECIPES", THUMBNAIL).start().await;
    let mut uploads = Vec::new();
    for bucket in [&SEAWEEDFS, &GARAGE, &AZURITE] {
        let mut request = TRANSPARENT_PNG.upload_request();
        request["bucket"] = json!(bucket.alias);
        let client = server.client();
        let id = client.upload(&request, TRANSPARENT_PNG.file).await;
        let before = client.wait_until_delivered(&id, &JOB_EVENTS).await;
        uploads.push((bucket, id, before));
    }
    server.stop();

    let server = config.set("RECIPES", LATER).start().await;
    let client = server.client();
    for (bucket, id, before) in &uploads {
        let folder = format!("{}.outputs", text(&before["key"]));
        let kept = format!("{folder}/small/100.webp");
        let old_file = bucket.get(&kept).await;

        let idempotency_key = format!("again-{id}");
        let started = client.process(&idempotency_key, id, "photo").await;
        let started = started.expect(202);
        assert_eq!(started["file"], before["file"], "still the same version");
        let (old_job, new_job) = (&before["jobs"][0], &started["jobs"][0]);
        assert_eq!(new_job["name"], "small");
        assert_ne!(new_job["id"], old_job["id"]);
        let [completed, ended, ready] = JOB_EVENTS;
        let types = [completed, ended, ready, ended, ready];
        let after = client.wait_until_delivered(id, &types).await;
        let repeated = client.process(&idempotency_key, id, "photo").await;
        assert_eq!(repeated.expect(200)["jobs"], after["jobs"]);
        assert_eq!(after["jobs"].as_array().unwrap().len(), 1);
        let job = &after["jobs"][0];
        assert_eq!((&job["id"], &job["attempts"]), (&new_job["id"], &json!(1)));
        let keys = ["60", "100"].map(|size| format!("{folder}/small/{size}.webp"));
        assert_eq!(output_keys(job), keys);
        assert_ne!(
            bucket.get(&kept).await,
            old_file,
            "the URL has the new file"
        );
        let last = &receiver.tries(id, "file.ready", 2).await[1];
        assert_eq!(last.event["data"]["jobs"], after["jobs"]);

        // What the new run did not store again is still there, but no longer part of the upload.
        let stale = format!("{folder}/small/50.webp");
        assert!(bucket.head(&stale).await.is_some());
        let unknown = client.download(id, &json!({ "output_key": stale })).await;
        unknown.expect_error(422, "unknown_output");
        let known = client.download(id, &json!({ "output_key": kept })).await;
        known.expect(200);

        let started = client.process(&format!("more-{id}"), id, "details").await;
        assert_eq!(started.expect(202)["recipe"], "details");
        let types = [completed, ended, ready, ended, ready, ended, ready];
        let both = client.wait_until_delivered(id, &types).await;
        assert_eq!(both["jobs"][0], after["jobs"][0], "the other job stays");
        assert_eq!(both["jobs"][1]["name"], "large");
        let last = &receiver.tries(id, "file.ready", 3).await[2];
        assert_eq!(last.event["data"]["jobs"], both["jobs"]);

        client.delete(id).await.expect(202);
        client.wait_until_deleted(id).await;
        let mut keys = vec![stale, kept, text(&before["key"]).to_owned()];
        keys.extend(both["jobs"].as_array().unwrap().iter().flat_map(|job| {
            let keys = output_keys(job).into_iter();
            keys.map(str::to_owned).collect::<Vec<_>>()
        }));
        for key in keys {
            assert!(bucket.head(&key).await.is_none(), "{key} is left");
        }
        let deleted = client.process("deleted", id, "photo").await;
        deleted.expect_error(409, "upload_deleted");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn does_not_replace_a_job_that_has_not_ended() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let gate = seaweedfs_gate().await;
    let server = ServerConfig::new(&database, &receiver)
        .bucket_behind(&gate, &SEAWEEDFS)
        .set("RECIPES", THUMBNAIL.replace("[\"image/*\"]", "[]"))
        .start()
        .await;
    let client = server.client();
    let request = TRANSPARENT_PNG.upload_request();
    let id = client.upload(&request, TRANSPARENT_PNG.file).await;
    client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;

    // Without its file the job cannot end, however fast the node is.
    gate.close();
    client.process("first", &id, "photo").await.expect(202);
    let answer = client.process("again", &id, "photo").await;
    answer.expect_error(409, "job_pending");

    gate.open();
    let types = [&COMPLETION_EVENTS[..], &["job.completed", "file.ready"]].concat();
    client.wait_until_delivered(&id, &types).await;
    // The refused request has not used up its key.
    client.process("again", &id, "photo").await.expect(202);
}

/// Somebody replaced the file, so the bytes that were verified are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn never_processes_another_file_at_the_key() {
    if !is_image_tested() {
        return;
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("RECIPES", THUMBNAIL.replace("[\"image/*\"]", "[]"))
        .start()
        .await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &AZURITE] {
        let mut request = TRANSPARENT_PNG.upload_request();
        request["bucket"] = json!(bucket.alias);
        let id = client.upload(&request, TRANSPARENT_PNG.file).await;
        client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
        let other = [TRANSPARENT_PNG.file, b"\n"].concat();
        bucket.put(text(&request["key"]), "image/png", &other).await;

        client.process(&id, &id, "photo").await.expect(202);
        let failed = receiver.first_try(&id, "job.failed").await;
        assert_eq!(failed.event["data"]["job"]["error"]["code"], "file_changed");
    }
}
