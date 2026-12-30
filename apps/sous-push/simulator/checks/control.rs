use std::sync::Arc;

use axum::{Router, body::Body};
use http::{Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::simulator;
use crate::{control::router, sim::behaviour::Behaviour};

async fn call(router: &Router, method: &str, path: &str, body: &Value) -> Response<Body> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    router.clone().oneshot(request).await.unwrap()
}

async fn json_of(response: Response<Body>) -> Value {
    let body = response.into_body().collect().await.unwrap();
    serde_json::from_slice(&body.to_bytes()).unwrap()
}

#[tokio::test]
async fn control_shows_counts_and_changes_the_behaviour() {
    let (simulator, _local) = simulator(Behaviour::default()).await;
    let router = router(Arc::new(simulator));

    let counts = json_of(call(&router, "GET", "/counts", &Value::Null).await).await;
    assert_eq!(counts["accepted"], 0);

    let rule = json!({
        "service": "fcm",
        "matching": { "share_of_requests": 0.01 },
        "ending": { "answer": { "status": 503, "headers": [["retry-after", "1"]] } },
    });
    let behaviour = json!({ "delay_ms": { "start": 20, "end": 80 }, "rules": [rule] });
    let answer = call(&router, "PUT", "/behaviour", &behaviour).await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    let answer = call(&router, "PUT", "/behaviour", &json!({ "speed": 1 })).await;
    assert_eq!(answer.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let answer = call(&router, "DELETE", "/requests", &Value::Null).await;
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn control_has_subscriptions_of_browsers() {
    let (simulator, _local) = simulator(Behaviour::default()).await;
    let router = router(Arc::new(simulator));
    let path = "/subscriptions?origin=https://push.example&first=2&count=2";

    let subscriptions = json_of(call(&router, "GET", path, &Value::Null).await).await;

    let endpoint = "https://push.example/device-0000000000000002";
    assert_eq!(subscriptions[0]["endpoint"], endpoint);
    assert_eq!(
        subscriptions[1]["keys"]["p256dh"].as_str().unwrap().len(),
        87
    );
    assert_eq!(subscriptions.as_array().unwrap().len(), 2);
}
