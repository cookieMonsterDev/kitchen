//! Simulator checks for Windows Notification Services and Entra ID login (stub until Phase 5C).

use bytes::Bytes;
use reqwest::Certificate;

use super::{
    CREDENTIALS,
    client::{Client, request},
    simulator,
};
use crate::sim::behaviour::Behaviour;

#[tokio::test]
async fn wns_stub_answers_501() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let cert = Certificate::from_pem(CREDENTIALS.ca_pem.as_bytes()).unwrap();
    let client = reqwest::Client::builder()
        .add_root_certificate(cert)
        .http1_only()
        .build()
        .unwrap();
    let response = client
        .post(format!("{}/channel/1", local.wns))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 501);

    let login = Client::connect(&local.wns_login).await;
    let req = request(
        &local.wns_login,
        "/00000000-0000-0000-0000-000000000001/oauth2/v2.0/token",
    )
    .method("POST")
    .body(Bytes::new())
    .unwrap();
    let response = login.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 501);
}
