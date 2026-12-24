//! Black-box tests of the running server. They rely only on what `docs/` promises.

mod access;
mod azure;
mod bucket_events;
mod conversions;
mod expiry;
mod fixtures;
mod multipart;
mod nodes;
mod outages;
mod processing;
mod sandbox;
mod shutdown;
mod support;
mod telemetry;
mod uploads;
mod verification;
mod webhooks;

use std::{fs, os::unix::fs::PermissionsExt};

use support::{Database, Server, WebhookReceiver, is_image_tested, run_to_exit};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_health_checks_and_stops_on_sigterm() {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let server = Server::start(&database, &receiver).await;
    assert_eq!(server.status("/health/live").await, Some(200));
    assert_eq!(server.status("/health/ready").await, Some(200));
    assert!(server.healthcheck().success());
    server.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_database_from_other_users() {
    if is_image_tested() {
        return; // Its files are out of reach, and the program is the same.
    }
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let _server = Server::start(&database, &receiver).await;
    for suffix in ["", "-wal", "-shm"] {
        let file = fs::metadata(database.path() + suffix).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600, "{suffix}");
    }
}

#[test]
fn refuses_to_start_with_an_invalid_configuration() {
    let output = run_to_exit(&[
        ("DATABASE_PATH", "sous-files.db"),
        ("MAX_CONCURRENT_REQUESTS", "none"),
        (
            "RECIPES",
            "[[recipe]]\nname = \"photo\"\nmatch = [\"text/*\"]",
        ),
    ]);
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    for problem in [
        "SOUS_FILES_DATABASE_PATH must be an absolute path",
        "SOUS_FILES_MAX_CONCURRENT_REQUESTS is invalid",
        "SOUS_FILES_BUCKETS is required",
        "SOUS_FILES_API_KEYS is required",
        "SOUS_FILES_WEBHOOK_URL is required",
        "SOUS_FILES_WEBHOOK_SECRETS is required",
        "SOUS_FILES_RECIPES recipe photo: needs at least one [[recipe.job]]",
    ] {
        assert!(message.contains(problem), "{message}");
    }
}
