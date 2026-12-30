//! Simulator checks for Huawei HarmonyOS Push Kit v3 (stub until Phase 5B).

use bytes::Bytes;

use super::{
    client::{Client, request},
    simulator,
};
use crate::sim::behaviour::Behaviour;

#[tokio::test]
async fn harmonyos_stub_answers_501() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.harmonyos).await;
    let req = request(&local.harmonyos, "/v3/harmony-shop-example/messages:send")
        .method("POST")
        .body(Bytes::new())
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 501);
}
