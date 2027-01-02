//! Simulator checks for Ubuntu Touch (UBports) push service (`POST /notify`).

use jiff::{Timestamp, ToSpan};
use reqwest::Certificate;
use serde_json::{Value, json};

use super::{CREDENTIALS, simulator};
use crate::sim::{
    behaviour::{Answer, Behaviour, Rule, Service},
    credentials::UBUNTU_TOUCH_APP_ID,
};

fn http1_client() -> reqwest::Client {
    let cert = Certificate::from_pem(CREDENTIALS.ca_pem.as_bytes()).unwrap();
    reqwest::Client::builder()
        .add_root_certificate(cert)
        .http1_only()
        .build()
        .unwrap()
}

fn future_iso() -> String {
    (Timestamp::now() + 1.hour()).to_string()
}

#[tokio::test]
async fn ubuntu_touch_validates_requests_and_applies_rules() {
    let (sim, local) = simulator(Behaviour::default()).await;
    let client = http1_client();
    let url = format!("{}/notify", local.ubuntu_touch);

    // Valid notification request -> 200 {"ok":true}.
    let valid = json!({
        "appid": UBUNTU_TOUCH_APP_ID,
        "token": "LeA4tRQG9hhEkuhngdouoA==",
        "expire_on": future_iso(),
        "replace_tag": "tag-1",
        "data": {
            "message": { "sous_push": { "id": "msg_1" } },
            "notification": {
                "tag": "tag-1",
                "card": { "summary": "Hello", "persist": true, "popup": true }
            }
        }
    });
    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .body(valid.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body, json!({ "ok": true }));

    // Wrong Content-Type -> 415 invalid-request.
    let response = client
        .post(&url)
        .header("content-type", "text/plain")
        .body(valid.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 415);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "invalid-request");

    // Wrong appid -> 401 unauthorized.
    let wrong_app = json!({
        "appid": "other.example_app",
        "token": "LeA4tRQG9hhEkuhngdouoA==",
        "expire_on": future_iso(),
        "data": {}
    });
    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .body(wrong_app.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "unauthorized");

    // Past expire_on -> 400 invalid-request.
    let past = json!({
        "appid": UBUNTU_TOUCH_APP_ID,
        "token": "LeA4tRQG9hhEkuhngdouoA==",
        "expire_on": "2020-01-01T00:00:00Z",
        "data": {}
    });
    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .body(past.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "invalid-request");

    // Oversized body (> 6144 bytes) -> 413 invalid-request.
    let huge = json!({
        "appid": UBUNTU_TOUCH_APP_ID,
        "token": "LeA4tRQG9hhEkuhngdouoA==",
        "expire_on": future_iso(),
        "data": { "pad": "x".repeat(6200) }
    });
    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .body(huge.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "invalid-request");

    // Custom rule: 413 too-many-pending.
    sim.set_behaviour(Behaviour {
        rules: vec![Rule::answer(
            Service::UbuntuTouch,
            Answer::new(413).json(&json!({
                "error": "too-many-pending",
                "message": "Too many pending notifications",
                "extra": { "last": "secret" }
            })),
        )],
        ..Behaviour::default()
    });
    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .body(valid.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "too-many-pending");
}
