//! Black-box tests of the running server. They rely only on what sous-docs promises.

mod activity;
mod backend;
mod channels;
mod connections;
mod control;
mod failures;
mod history;
mod limits;
mod publications;
mod status;
mod support;
mod telemetry;
mod tokens;
mod transports;
mod webhooks;

use std::time::Duration;

use support::{HttpConnection, ServerConfig, run_to_exit};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_health_checks_and_stops_on_sigterm() {
    let server = ServerConfig::new().start().await;
    assert_eq!(server.status("/health/live").await, Some(200));
    assert_eq!(server.status("/health/ready").await, Some(200));
    assert!(server.run_beside("healthcheck").status.success());
    server.stop();
}

/// A proxy keeps connections open that carry no request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_http_connection_does_not_delay_the_shutdown() {
    let server = ServerConfig::new().start().await;
    let mut idle = HttpConnection::open(server.address()).await;
    assert_eq!(idle.status("/health/ready").await, 200);
    let stopped = tokio::task::spawn_blocking(move || server.stop());
    assert!(stopped.await.unwrap() < Duration::from_secs(2));
}

#[test]
fn refuses_to_start_with_an_invalid_configuration() {
    let output = run_to_exit(&[("WORKERS", "none"), ("ALLOW_ANONYMOUS", "maybe")]);
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    for problem in [
        "SOUS_REALTIME_WORKERS is invalid",
        "SOUS_REALTIME_ALLOW_ANONYMOUS is invalid",
    ] {
        assert!(message.contains(problem), "{message}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_to_share_the_address_with_another_server() {
    let server = ServerConfig::new().start().await;
    let output = server.run_beside("serve");
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(message.contains("cannot listen on"), "{message}");
}
