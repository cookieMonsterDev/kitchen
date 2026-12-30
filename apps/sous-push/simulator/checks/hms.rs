//! Simulator checks for Huawei HMS Push Kit and its OAuth2 login (stub until Phase 5A).

use bytes::Bytes;

use super::{
    client::{Client, request},
    simulator,
};
use crate::sim::behaviour::Behaviour;

#[tokio::test]
async fn hms_stub_answers_501() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.hms).await;
    let req = request(&local.hms, "/v1/100200300/messages:send")
        .method("POST")
        .body(Bytes::new())
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 501);

    let login = Client::connect(&local.hms_login).await;
    let req = request(&local.hms_login, "/oauth2/v3/token")
        .method("POST")
        .body(Bytes::new())
        .unwrap();
    let response = login.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 501);
}
