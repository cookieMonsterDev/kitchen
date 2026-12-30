//! Simulator checks for Ubuntu Touch push service (stub until Phase 5C).

use reqwest::Certificate;

use super::{CREDENTIALS, simulator};
use crate::sim::behaviour::Behaviour;

#[tokio::test]
async fn ubuntu_touch_stub_answers_501() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let cert = Certificate::from_pem(CREDENTIALS.ca_pem.as_bytes()).unwrap();
    let client = reqwest::Client::builder()
        .add_root_certificate(cert)
        .http1_only()
        .build()
        .unwrap();
    let response = client
        .post(format!("{}/notify", local.ubuntu_touch))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 501);
}
