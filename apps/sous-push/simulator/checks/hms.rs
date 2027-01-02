//! Simulator checks for Huawei HMS Push Kit v1 and its OAuth2 login service.

use bytes::Bytes;
use serde_json::{Value, json};

use super::{
    client::{Client, request},
    simulator,
};
use crate::sim::{
    behaviour::{Answer, Behaviour, Rule, Service},
    credentials::{HMS_CLIENT_ID, HMS_CLIENT_SECRET},
};

async fn obtain_token(client: &Client, url: &str) -> String {
    let form = format!(
        "grant_type=client_credentials&client_id={HMS_CLIENT_ID}&client_secret={HMS_CLIENT_SECRET}"
    );
    let req = request(url, "/oauth2/v3/token")
        .method("POST")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Bytes::from(form))
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["token_type"], "Bearer");
    assert!(body["expires_in"].as_u64().unwrap() > 0);
    body["access_token"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn hms_oauth_login_validates_credentials() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let login = Client::connect(&local.hms_login).await;

    let token = obtain_token(&login, &local.hms_login).await;
    assert!(!token.is_empty());

    // Wrong secret -> error 1101 / sub_error 12304.
    let bad = request(&local.hms_login, "/oauth2/v3/token")
        .method("POST")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Bytes::from(format!(
            "grant_type=client_credentials&client_id={HMS_CLIENT_ID}&client_secret=wrong"
        )))
        .unwrap();
    let response = login.send(bad).await.unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["error"], 1101);
    assert_eq!(body["sub_error"], 12304);

    // Wrong client_id -> sub_error 20003.
    let bad_id = request(&local.hms_login, "/oauth2/v3/token")
        .method("POST")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Bytes::from(format!(
            "grant_type=client_credentials&client_id=999&client_secret={HMS_CLIENT_SECRET}"
        )))
        .unwrap();
    let response = login.send(bad_id).await.unwrap();
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["sub_error"], 20003);
}

#[tokio::test]
async fn hms_send_validates_token_and_payload_and_applies_rules() {
    let (sim, local) = simulator(Behaviour::default()).await;
    let login = Client::connect(&local.hms_login).await;
    let hms = Client::connect(&local.hms).await;
    let token = obtain_token(&login, &local.hms_login).await;
    let path = format!("/v1/{HMS_CLIENT_ID}/messages:send");

    // Valid notification.
    let valid_body = json!({
        "validate_only": false,
        "message": {
            "android": {
                "ttl": "3600s",
                "notification": {
                    "title": "Hello",
                    "body": "World",
                    "click_action": { "type": 3 }
                }
            },
            "token": ["hms-dev-1"]
        }
    });
    let req = request(&local.hms, &path)
        .method("POST")
        .header("content-type", "application/json; charset=UTF-8")
        .header("authorization", format!("Bearer {token}"))
        .body(Bytes::from(valid_body.to_string()))
        .unwrap();
    let response = hms.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80000000");

    // Missing click_action -> 80100001.
    let bad_body = json!({
        "validate_only": false,
        "message": {
            "android": { "notification": { "title": "Hello" } },
            "token": ["hms-dev-1"]
        }
    });
    let req = request(&local.hms, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Bytes::from(bad_body.to_string()))
        .unwrap();
    let response = hms.send(req).await.unwrap();
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80100001");

    // Data must be a string, not an object -> 80100001.
    let bad_data = json!({
        "validate_only": false,
        "message": { "data": { "a": "b" }, "token": ["hms-dev-1"] }
    });
    let req = request(&local.hms, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Bytes::from(bad_data.to_string()))
        .unwrap();
    let response = hms.send(req).await.unwrap();
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80100001");

    // Forgetting tokens causes 80200003 (token expired).
    sim.forget_access_tokens();
    let req = request(&local.hms, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Bytes::from(valid_body.to_string()))
        .unwrap();
    let response = hms.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80200003");

    // Custom behaviour rules work (e.g. 503 throttling).
    let fresh_token = obtain_token(&login, &local.hms_login).await;
    sim.set_behaviour(Behaviour {
        rules: vec![Rule::answer(Service::Hms, Answer::new(503))],
        ..Behaviour::default()
    });
    let req = request(&local.hms, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {fresh_token}"))
        .body(Bytes::from(valid_body.to_string()))
        .unwrap();
    let response = hms.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 503);
}
