//! Black-box tests of the running server.

mod support;

use support::{Database, Server, run_to_exit, status};

fn answers_health_checks_and_stops_on_sigterm(database: Database) {
    let server = Server::start(database);
    assert_eq!(status(&format!("{}/health/live", server.url)), Some(200));
    assert_eq!(status(&format!("{}/health/ready", server.url)), Some(200));
    assert!(server.healthcheck().success());
    assert!(server.terminate().success());
}

#[test]
fn runs_with_sqlite() {
    answers_health_checks_and_stops_on_sigterm(Database::Sqlite);
}

#[test]
#[ignore = "needs compose.test.yaml"]
fn runs_with_postgres() {
    answers_health_checks_and_stops_on_sigterm(Database::Postgres);
}

#[test]
fn refuses_to_start_with_an_invalid_configuration() {
    let output = run_to_exit(&[("SOUS_FILES_DATABASE_MAX_CONNECTIONS", "none")]);
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(
        message.contains("SOUS_FILES_DATABASE_URL is required"),
        "{message}"
    );
    assert!(
        message.contains("SOUS_FILES_DATABASE_MAX_CONNECTIONS is invalid"),
        "{message}"
    );
}
