//! How events reach the webhooks.

use reqwest::{Method, StatusCode};
use serde_json::json;

use crate::{
    fixtures::TRANSPARENT_PNG,
    processing::THUMBNAIL,
    support::{
        Answer, COMPLETION_EVENTS, Database, GARAGE, JOB_EVENTS, Reply, SEAWEEDFS, ServerConfig,
        WEBHOOK_SECRET, WebhookReceiver, is_image_tested, send_file, start_server, text,
        unique_key, upload_request,
    },
};

const FILE: &[u8] = b"hello";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn repeats_a_failed_delivery_unchanged() {
    let (_database, receiver, server) = start_server().await;
    let client = server.client();
    receiver.reply_with(Reply::status(StatusCode::INTERNAL_SERVER_ERROR));
    let id = client.upload(&upload_request(FILE), FILE).await;
    receiver.first_try(&id, "upload.completed").await;
    receiver.first_try(&id, "file.ready").await;
    let failing = client.wait_until_refused(&id).await;
    for event in failing["events"].as_array().unwrap() {
        assert_eq!(
            (&event["status"], &event["tries"]),
            (&json!("pending"), &json!(1))
        );
    }

    receiver.reply_with(Reply::accept());
    for event_type in COMPLETION_EVENTS {
        let tries = receiver.tries(&id, event_type, 2).await;
        assert_eq!(tries[0].event_id, tries[1].event_id);
        assert_eq!(tries[0].body, tries[1].body);
        let sent_at =
            |index: usize| -> i64 { tries[index].header("webhook-timestamp").parse().unwrap() };
        let wait = sent_at(1) - sent_at(0);
        assert!((4..=9).contains(&wait), "tried again after {wait} seconds");
    }
    let read = client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    for event in read["events"].as_array().unwrap() {
        assert_eq!(
            (&event["tries"], &event["last_error"]),
            (&json!(2), &json!(null))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn does_not_follow_a_redirect() {
    let (_database, receiver, server) = start_server().await;
    let client = server.client();
    receiver.reply_with(Reply::redirect(&format!("{}/elsewhere", receiver.url)));
    let id = client.upload(&upload_request(FILE), FILE).await;
    let read = client.wait_until_refused(&id).await;
    for event in read["events"].as_array().unwrap() {
        assert_eq!(event["status"], "pending");
    }
    for delivery in receiver.received() {
        assert_eq!(delivery.path, "/webhooks");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn signs_with_every_secret() {
    let database = Database::new();
    const NEW_SECRET: &str = "whsec_ZTJlLXdlYmhvb2stc2VjcmV0LTAwMDItbmV3";
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &receiver)
        .set("WEBHOOK_SECRETS", format!("{NEW_SECRET} {WEBHOOK_SECRET}"))
        .start()
        .await;
    let id = server.client().upload(&upload_request(FILE), FILE).await;
    let delivery = receiver.first_try(&id, "file.ready").await;
    let expected = [NEW_SECRET, WEBHOOK_SECRET].map(|secret| delivery.signature_by(secret));
    assert_eq!(delivery.header("webhook-signature"), expected.join(" "));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn redelivers_a_delivered_event() {
    let (_database, receiver, server) = start_server().await;
    let client = server.client();
    let id = client.upload(&upload_request(FILE), FILE).await;
    let before = client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    let event = &before["events"][0];

    let answer = client.redeliver(text(&event["id"])).await.expect(202);
    let mut expected = event.clone();
    expected["status"] = json!("pending");
    expected["tries"] = json!(0);
    assert_eq!(answer, expected);

    let deliveries = receiver.tries(&id, "upload.completed", 2).await;
    assert_eq!(deliveries[0].event_id, deliveries[1].event_id);
    assert_eq!(deliveries[0].body, deliveries[1].body);
    let after = client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    assert_eq!(after["events"], before["events"]);
    server.stop();
    assert_eq!(receiver.received().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn continues_the_trace_of_the_caller() {
    const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
    let (_database, receiver, server) = start_server().await;
    let client = server.client();
    let request = client
        .request(Method::POST, "/v1/uploads")
        .header("idempotency-key", "traced")
        .header("traceparent", format!("00-{TRACE_ID}-b7ad6b7169203331-01"))
        .json(&upload_request(FILE));
    let created = Answer::to(request).await.expect(201);
    assert!(send_file(&created["request"], FILE).await.is_success());
    let id = text(&created["id"]);
    client.check(id).await.expect(202);

    for event_type in COMPLETION_EVENTS {
        let delivery = receiver.first_try(id, event_type).await;
        let trace_id = delivery.header("traceparent").split('-').nth(1);
        assert_eq!(trace_id, Some(TRACE_ID));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn sends_each_service_only_its_own_events() {
    let (users_prefix, posts_prefix) = (unique_key(""), unique_key(""));
    // Each service has a bucket, or they share one.
    for posts_bucket in [GARAGE.alias, SEAWEEDFS.alias] {
        let database = Database::new();
        let [default, users, posts] = [
            WebhookReceiver::start().await,
            WebhookReceiver::start_for("users").await,
            WebhookReceiver::start_for("posts").await,
        ];
        let options = |webhook: &str, prefix: &str| {
            format!("webhook = \"{webhook}\"\nkey_prefixes = [\"{prefix}\"]")
        };
        let users_options = options("users", &users_prefix);
        let server = ServerConfig::new(&database, &default)
            .webhook("users", &users)
            .webhook("posts", &posts)
            .api_key("users", &[SEAWEEDFS.alias], &users_options)
            .api_key("posts", &[posts_bucket], &options("posts", &posts_prefix))
            .start()
            .await;
        for (api_key, bucket, prefix, receiver) in [
            ("users", SEAWEEDFS.alias, &users_prefix, &users),
            ("posts", posts_bucket, &posts_prefix, &posts),
            ("web", SEAWEEDFS.alias, &unique_key(""), &default),
        ] {
            let client = server.client_of(api_key);
            let mut request = upload_request(FILE);
            request["bucket"] = json!(bucket);
            request["key"] = json!(format!("{prefix}{posts_bucket}.txt"));
            let id = client.upload(&request, FILE).await;
            client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
            let received = receiver.received();
            let uploads = received
                .iter()
                .map(|event| &event.event["data"]["upload"]["id"]);
            assert_eq!(uploads.collect::<Vec<_>>(), [&json!(id), &json!(id)]);
        }
        for receiver in [&default, &users, &posts] {
            assert_eq!(receiver.received().len(), COMPLETION_EVENTS.len());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn sends_the_events_of_an_import_and_a_later_run_to_the_webhook_of_its_api_key() {
    let database = Database::new();
    let [default, posts] = [
        WebhookReceiver::start().await,
        WebhookReceiver::start_for("posts").await,
    ];
    let mut config = ServerConfig::new(&database, &default)
        .webhook("posts", &posts)
        .api_key("posts", &[SEAWEEDFS.alias], "webhook = \"posts\"");
    // Only the image has the tools for jobs.
    if is_image_tested() {
        config = config.set("RECIPES", THUMBNAIL);
    }
    let server = config.start().await;
    let client = server.client_of("posts");
    let key = unique_key("cat.png");
    SEAWEEDFS.put(&key, "image/png", TRANSPARENT_PNG.file).await;
    let request = json!({
        "bucket": SEAWEEDFS.alias,
        "key": key,
        "owner": "ann",
        "recipe": "none",
    });
    let imported = client.import(&key, &request).await.expect(201);
    let id = text(&imported["id"]);
    client.wait_until_delivered(id, &COMPLETION_EVENTS).await;
    let mut expected = COMPLETION_EVENTS.to_vec();
    if is_image_tested() {
        client.process(&key, id, "photo").await.expect(202);
        expected.extend(&JOB_EVENTS[1..]);
        client.wait_until_delivered(id, &expected).await;
    }
    let received = posts.received();
    let mut types: Vec<_> = received
        .iter()
        .map(|try_| text(&try_.event["type"]))
        .collect();
    types.sort_unstable();
    expected.sort_unstable();
    assert_eq!(types, expected);
    assert!(default.received().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn waiting_events_go_to_the_webhook_that_their_api_key_has_now() {
    let database = Database::new();
    let [default, users] = [
        WebhookReceiver::start().await,
        WebhookReceiver::start_for("users").await,
    ];
    default.reply_with(Reply::status(StatusCode::INTERNAL_SERVER_ERROR));
    let config = ServerConfig::new(&database, &default);
    let server = config
        .clone()
        .api_key("users", &[SEAWEEDFS.alias], "")
        .start()
        .await;
    let client = server.client_of("users");
    let id = client.upload(&upload_request(FILE), FILE).await;
    client.wait_until_refused(&id).await;
    server.stop();
    let tries = default.received().len();

    // Nobody knows where the events of a removed API key belong once webhooks are named.
    let config = config.webhook("users", &users);
    let server = config.clone().start().await;
    let warning = "events wait for an API key that is not configured";
    assert!(server.output().contains(warning));
    server.stop();

    let server = config
        .api_key("users", &[SEAWEEDFS.alias], "webhook = \"users\"")
        .start()
        .await;
    let client = server.client_of("users");
    let read = client.wait_until_delivered(&id, &COMPLETION_EVENTS).await;
    client
        .redeliver(text(&read["events"][0]["id"]))
        .await
        .expect(202);
    users.tries(&id, "upload.completed", 2).await;
    assert_eq!(default.received().len(), tries);
    assert!(!server.output().contains(warning));
}
