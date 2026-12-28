//! Presigned URLs to download files and outputs.

use reqwest::{Response, StatusCode};
use serde_json::{Value, json};

use crate::{
    fixtures::TRANSPARENT_PNG,
    processing::THUMBNAIL,
    support::{
        AZURITE, Bucket, COMPLETION_EVENTS, Client, Database, GARAGE, JOB_EVENTS, SEAWEEDFS,
        ServerConfig, WebhookReceiver, eventually, is_image_tested, start_server, text, time,
        unique_key, upload_request,
    },
};

const FILE: &[u8] = b"hello";

/// Gets a URL that belongs to the public endpoint of the bucket, and calls it.
async fn download(client: &Client, id: &str, body: &Value, bucket: &Bucket, key: &str) -> Response {
    let url = download_url(client, id, body).await;
    let url_start = format!("{}?", bucket.url(key));
    assert!(url.starts_with(&url_start), "{}", bucket.alias);
    let response = reqwest::get(url).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{}", bucket.alias);
    response
}

async fn download_url(client: &Client, id: &str, body: &Value) -> String {
    let answer = client.download(id, body).await.expect(200);
    text(&answer["url"]).to_owned()
}

#[track_caller]
fn assert_headers(response: &Response, expected: [(&str, &str); 3]) {
    for (name, value) in expected {
        let header = response.headers().get(name).expect(name);
        assert_eq!(header.to_str().unwrap(), value, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn downloads_a_completed_file() {
    let (_database, _receiver, server) = start_server().await;
    let client = server.client();
    for bucket in [&SEAWEEDFS, &GARAGE, &AZURITE] {
        let mut request = upload_request(FILE);
        request["bucket"] = json!(bucket.alias);
        request["key"] = json!(unique_key("Größe 1+2 & 猫%.txt"));
        let key = text(&request["key"]);
        let id = &client.upload(&request, FILE).await;
        client.wait_until_delivered(id, &COMPLETION_EVENTS).await;

        let short = client.download(id, &json!({ "lifetime_seconds": 1 })).await;
        let short = short.expect(200);

        let plain = download(&client, id, &json!({}), bucket, key).await;
        assert_eq!(plain.headers()["content-type"], "text/plain");
        assert!(!plain.headers().contains_key("content-disposition"));
        assert_eq!(plain.bytes().await.unwrap(), FILE);

        let body = json!({
            "filename": "Größe \"1+2\" & 猫.csv",
            "content_type": "text/csv; charset=utf-8",
            "cache_control": "private, max-age=60",
        });
        let changed = download(&client, id, &body, bucket, key).await;
        let disposition = "attachment; filename=\"Gr__e _1+2_ & _.csv\"; \
                           filename*=UTF-8''Gr%C3%B6%C3%9Fe%20%221%2B2%22%20%26%20%E7%8C%AB.csv";
        let expected = [
            ("content-disposition", disposition),
            ("content-type", "text/csv; charset=utf-8"),
            ("cache-control", "private, max-age=60"),
        ];
        assert_headers(&changed, expected);
        assert_eq!(changed.bytes().await.unwrap(), FILE);

        let url = download_url(&client, id, &body).await;
        for (signed, other) in [("attachment", "inline"), ("csv%3B", "html%3B")] {
            assert!(url.contains(signed), "{signed}");
            let refused = reqwest::get(url.replace(signed, other)).await.unwrap();
            assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{}", bucket.alias);
        }

        eventually("the end of the URL", async || {
            let response = reqwest::get(text(&short["url"])).await.unwrap();
            response.status().is_client_error().then_some(())
        })
        .await;
        assert!(time(&short["expires_at"]) <= jiff::Timestamp::now());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs compose.test.yaml"]
async fn downloads_an_output() {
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
    for bucket in [&SEAWEEDFS, &GARAGE, &AZURITE] {
        let mut request = TRANSPARENT_PNG.upload_request();
        request["bucket"] = json!(bucket.alias);
        let id = client.upload(&request, TRANSPARENT_PNG.file).await;
        let read = client.wait_until_delivered(&id, &JOB_EVENTS).await;
        let key = text(&read["jobs"][0]["outputs"][0]["key"]);

        let body = json!({
            "output_key": key,
            "filename": "猫.webp",
            "disposition": "inline",
            "cache_control": "no-store",
        });
        let output = download(&client, &id, &body, bucket, key).await;
        let disposition = "inline; filename=\"_.webp\"; filename*=UTF-8''%E7%8C%AB.webp";
        let expected = [
            ("content-disposition", disposition),
            ("content-type", "image/webp"),
            ("cache-control", "no-store"),
        ];
        assert_headers(&output, expected);
        assert_eq!(output.bytes().await.unwrap(), bucket.get(key).await.1);
    }
}
