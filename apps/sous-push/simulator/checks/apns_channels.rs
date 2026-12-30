//! Simulator checks for Apple APNs Broadcast Channel management (stub until Phase 3C).

use bytes::Bytes;

use super::{
    client::{Client, request},
    simulator,
};
use crate::sim::behaviour::Behaviour;

#[tokio::test]
async fn apns_channels_stub_answers_501() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let client = Client::connect(&local.apns_channels).await;
    let req = request(&local.apns_channels, "/1/apps/com.example.shop/channels")
        .method("POST")
        .body(Bytes::new())
        .unwrap();
    let response = client.send(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 501);
}
