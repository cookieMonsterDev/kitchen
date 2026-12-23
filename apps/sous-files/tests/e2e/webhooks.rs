//! How events reach the webhook endpoint.

use reqwest::{Method, StatusCode};
use serde_json::json;

use crate::support::{
    Answer, COMPLETION_EVENTS, Database, Reply, Server, ServerConfig, WEBHOOK_SECRET,
    WebhookReceiver, send_file, text, upload_request,
};

const FILE: &[u8] = b"hello";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn repeats_a_failed_delivery_unchanged() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    receiver.reply_with(Reply::status(StatusCode::INTERNAL_SERVER_ERROR));
    let id = client.upload(&upload_request(FILE), FILE).await;
    receiver.first_try(&id, "upload.completed").await;
    receiver.first_try(&id, "file.ready").await;
    let failing = client
        .wait_until(&id, |upload| {
            let events = upload["events"].as_array().unwrap();
            events
                .iter()
                .all(|event| event["last_error"] != json!(null))
        })
        .await;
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
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    let client = server.client();
    receiver.reply_with(Reply::redirect(&format!("{}/elsewhere", receiver.url)));
    let id = client.upload(&upload_request(FILE), FILE).await;
    let read = client
        .wait_until(&id, |upload| {
            let events = upload["events"].as_array().unwrap();
            events.len() == 2
                && events
                    .iter()
                    .all(|event| event["last_error"] != json!(null))
        })
        .await;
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
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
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
    let database = Database::new();
    const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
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
