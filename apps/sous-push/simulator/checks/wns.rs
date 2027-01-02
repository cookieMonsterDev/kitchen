//! Simulator checks for Windows Push Notification Services (WNS) and Entra ID OAuth2 login.

use bytes::Bytes;
use reqwest::Certificate;
use serde_json::Value;

use super::{
    CREDENTIALS,
    client::{Client, request},
    simulator,
};
use crate::sim::{
    behaviour::{Answer, Behaviour, Rule, Service},
    credentials::{WNS_CLIENT_ID, WNS_CLIENT_SECRET, WNS_TENANT_ID},
};

fn http1_client() -> reqwest::Client {
    let cert = Certificate::from_pem(CREDENTIALS.ca_pem.as_bytes()).unwrap();
    reqwest::Client::builder()
        .add_root_certificate(cert)
        .http1_only()
        .build()
        .unwrap()
}

async fn obtain_token(client: &Client, url: &str) -> String {
    let form = format!(
        "grant_type=client_credentials&client_id={WNS_CLIENT_ID}&client_secret={WNS_CLIENT_SECRET}\
         &scope=https%3A%2F%2Fwns.windows.com%2F.default"
    );
    let path = format!("/{WNS_TENANT_ID}/oauth2/v2.0/token");
    let req = request(url, &path)
        .method("POST")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Bytes::from(form))
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["token_type"], "Bearer");
    assert!(body["expires_in"].as_str().unwrap().parse::<u32>().unwrap() > 0);
    body["access_token"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn wns_entra_login_validates_credentials_and_scope() {
    let (_sim, local) = simulator(Behaviour::default()).await;
    let login = Client::connect(&local.wns_login).await;

    let token = obtain_token(&login, &local.wns_login).await;
    assert!(!token.is_empty());

    let path = format!("/{WNS_TENANT_ID}/oauth2/v2.0/token");
    // Wrong secret -> AADSTS7000215.
    let bad_secret = request(&local.wns_login, &path)
        .method("POST")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Bytes::from(format!(
            "grant_type=client_credentials&client_id={WNS_CLIENT_ID}&client_secret=wrong\
             &scope=https%3A%2F%2Fwns.windows.com%2F.default"
        )))
        .unwrap();
    let response = login.send(bad_secret).await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert!(
        body["error_description"]
            .as_str()
            .unwrap()
            .starts_with("AADSTS7000215")
    );

    // Wrong tenant -> AADSTS90002.
    let bad_tenant = request(&local.wns_login, "/wrong-tenant/oauth2/v2.0/token")
        .method("POST")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Bytes::from(format!(
            "grant_type=client_credentials&client_id={WNS_CLIENT_ID}&client_secret={WNS_CLIENT_SECRET}\
             &scope=https%3A%2F%2Fwns.windows.com%2F.default"
        )))
        .unwrap();
    let response = login.send(bad_tenant).await.unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = serde_json::from_slice(response.body()).unwrap();
    assert!(
        body["error_description"]
            .as_str()
            .unwrap()
            .starts_with("AADSTS90002")
    );
}

#[tokio::test]
async fn wns_validates_toast_xml_raw_headers_token_expiry_and_rules() {
    let (sim, local) = simulator(Behaviour::default()).await;
    let login = Client::connect(&local.wns_login).await;
    let token = obtain_token(&login, &local.wns_login).await;
    let client = http1_client();
    let url = format!("{}/?token=AwYAAAB-sim-1", local.wns);

    let toast_xml = r#"<toast launch="{&quot;sous_push&quot;:{&quot;id&quot;:&quot;msg_1&quot;}}"><visual><binding template="ToastGeneric"><text>Hello &amp; welcome</text></binding></visual></toast>"#;
    let response = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "text/xml")
        .header("x-wns-type", "wns/toast")
        .header("x-wns-ttl", "3600")
        .header("x-wns-priority", "1")
        .body(toast_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.headers().get("x-wns-status").unwrap(), "received");
    assert!(response.headers().get("x-wns-msg-id").is_some());

    // Valid raw notification.
    let response = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/octet-stream")
        .header("x-wns-type", "wns/raw")
        .header("x-wns-cache-policy", "cache")
        .body(r#"{"sous_push":{"id":"msg_2","silent":true}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);

    // Unescaped '&' in toast XML -> 400.
    let bad_xml = r#"<toast><visual><binding template="ToastGeneric"><text>A & B</text></binding></visual></toast>"#;
    let response = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "text/xml")
        .header("x-wns-type", "wns/toast")
        .body(bad_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);

    // Forbidden Windows Phone header -> 400.
    let response = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "text/xml")
        .header("x-wns-type", "wns/toast")
        .header("x-wns-suppresspopup", "true")
        .body(toast_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);

    // Body > 5000 bytes -> 413.
    let response = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/octet-stream")
        .header("x-wns-type", "wns/raw")
        .body("x".repeat(5001))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);

    // Forgotten token -> 401.
    sim.forget_access_tokens();
    let response = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "text/xml")
        .header("x-wns-type", "wns/toast")
        .body(toast_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    // Custom rule: 410 Gone and 413 channelthrottled.
    let fresh = obtain_token(&login, &local.wns_login).await;
    sim.set_behaviour(Behaviour {
        rules: vec![
            Rule::answer(Service::Wns, Answer::new(410)).times(1),
            Rule::answer(
                Service::Wns,
                Answer::new(413).header("x-wns-status", "channelthrottled"),
            )
            .times(1),
        ],
        ..Behaviour::default()
    });
    let r1 = client
        .post(&url)
        .header("authorization", format!("Bearer {fresh}"))
        .header("content-type", "text/xml")
        .header("x-wns-type", "wns/toast")
        .body(toast_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status().as_u16(), 410);
    let r2 = client
        .post(&url)
        .header("authorization", format!("Bearer {fresh}"))
        .header("content-type", "text/xml")
        .header("x-wns-type", "wns/toast")
        .body(toast_xml)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status().as_u16(), 413);
    assert_eq!(
        r2.headers().get("x-wns-status").unwrap(),
        "channelthrottled"
    );
}
