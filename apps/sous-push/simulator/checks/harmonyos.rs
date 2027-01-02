//! Simulator checks for Huawei HarmonyOS 5+ Push Kit v3 and signed receipt helpers.

use aws_lc_rs::{rand::SystemRandom, rsa, signature::RSA_PSS_SHA256};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use bytes::Bytes;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    client::{Client, request},
    simulator,
};
use crate::sim::{
    behaviour::{Answer, Behaviour, Rule, Service},
    credentials::{
        Credentials, HARMONYOS_KEY_ID, HARMONYOS_PROJECT_ID, HARMONYOS_RECEIPT_USER,
        HARMONYOS_SUB_ACCOUNT, harmonyos_receipt_key,
    },
    harmonyos::{receipt_body, receipt_signature},
};

fn sign_harmonyos_jwt(credentials: &Credentials, iat: i64, exp: i64) -> String {
    let header = json!({
        "alg": "PS256",
        "typ": "JWT",
        "kid": HARMONYOS_KEY_ID,
    });
    let claims = json!({
        "aud": "https://oauth-login.cloud.huawei.com/oauth2/v3/token",
        "iss": HARMONYOS_SUB_ACCOUNT,
        "iat": iat,
        "exp": exp,
    });
    let mut text = BASE64_URL_SAFE_NO_PAD.encode(header.to_string());
    text.push('.');
    BASE64_URL_SAFE_NO_PAD.encode_string(claims.to_string(), &mut text);
    let key = rsa::KeyPair::from_pkcs8(credentials.harmonyos_key.serialized_der()).unwrap();
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(
        &RSA_PSS_SHA256,
        &SystemRandom::new(),
        text.as_bytes(),
        &mut signature,
    )
    .unwrap();
    text.push('.');
    BASE64_URL_SAFE_NO_PAD.encode_string(&signature, &mut text);
    text
}

#[tokio::test]
async fn harmonyos_validates_ps256_jwt_payload_and_rules() {
    let credentials = std::sync::Arc::new(Credentials::generate());
    let mut sim = crate::sim::Simulator::new(
        credentials.clone(),
        Behaviour::default(),
        crate::sim::record::Keep::All,
    );
    let local = sim.listen_locally().await.unwrap();
    let client = Client::connect(&local.harmonyos).await;
    let path = format!("/v3/{HARMONYOS_PROJECT_ID}/messages:send");
    let now = Timestamp::now().as_second();
    let jwt = sign_harmonyos_jwt(&credentials, now, now + 3600);

    // Valid notification (push-type: 0).
    let valid_body = json!({
        "payload": {
            "notification": {
                "category": "MARKETING",
                "title": "Hello",
                "body": "HarmonyOS",
                "clickAction": { "actionType": 0, "data": { "order": "42" } },
                "notifyId": 12345,
                "appMessageId": "msg_1"
            }
        },
        "target": { "token": ["harmony-dev-1"] },
        "pushOptions": { "ttl": 3600 }
    });
    let req = request(&local.harmonyos, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {jwt}"))
        .header("push-type", "0")
        .body(Bytes::from(valid_body.to_string()))
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80000000");

    // Valid background message (push-type: 6).
    let bg_body = json!({
        "payload": { "extraData": "{\"sync\":\"ok\"}" },
        "target": { "token": ["harmony-dev-1"] },
        "pushOptions": { "ttl": 3600 }
    });
    let req = request(&local.harmonyos, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {jwt}"))
        .header("push-type", "6")
        .body(Bytes::from(bg_body.to_string()))
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80000000");

    // Expired JWT -> 80200005.
    let expired_jwt = sign_harmonyos_jwt(&credentials, now - 7200, now - 3600);
    let req = request(&local.harmonyos, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {expired_jwt}"))
        .header("push-type", "0")
        .body(Bytes::from(valid_body.to_string()))
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80200005");

    // JWT lifetime > 24h -> 80300036.
    let long_jwt = sign_harmonyos_jwt(&credentials, now, now + 90_000);
    let req = request(&local.harmonyos, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {long_jwt}"))
        .header("push-type", "0")
        .body(Bytes::from(valid_body.to_string()))
        .unwrap();
    let response = client.send(req).await.unwrap();
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80300036");

    // Missing category -> 80100001.
    let no_cat = json!({
        "payload": {
            "notification": {
                "title": "Hello",
                "body": "World",
                "clickAction": { "actionType": 0 }
            }
        },
        "target": { "token": ["harmony-dev-1"] }
    });
    let req = request(&local.harmonyos, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {jwt}"))
        .header("push-type", "0")
        .body(Bytes::from(no_cat.to_string()))
        .unwrap();
    let response = client.send(req).await.unwrap();
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80100001");

    // Behaviour rule override works.
    sim.set_behaviour(Behaviour {
        rules: vec![Rule::answer(Service::Harmonyos, Answer::new(503))],
        ..Behaviour::default()
    });
    let req = request(&local.harmonyos, &path)
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {jwt}"))
        .header("push-type", "0")
        .body(Bytes::from(valid_body.to_string()))
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 503);
}

#[tokio::test]
async fn harmonyos_rejects_missing_bearer_and_builds_signed_receipts() {
    let (_sim, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.harmonyos).await;
    let req = request(
        &local.harmonyos,
        &format!("/v3/{HARMONYOS_PROJECT_ID}/messages:send"),
    )
    .method("POST")
    .body(Bytes::new())
    .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["code"], "80200001");

    let key = harmonyos_receipt_key();
    let header = receipt_signature(&key, HARMONYOS_RECEIPT_USER, 1_798_761_600_000, "abc");
    assert!(header.starts_with("timestamp=1798761600000; nonce=abc; value="));
    let payload = receipt_body(&[("tok-1", 2, 1_798_761_600_000)]);
    assert_eq!(payload["statuses"][0]["deliveryStatus"]["result"], 2);
}
