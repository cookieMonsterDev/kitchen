use std::fs;

use super::{CREDENTIALS, simulator};
use crate::{
    setup::{write_app, write_credentials},
    sim::behaviour::Behaviour,
};

#[tokio::test]
async fn an_app_for_the_server_names_files_and_services_that_exist() {
    let (_simulator, local) = simulator(Behaviour::default()).await;
    let directory = tempfile::tempdir().unwrap();
    // It is created.
    let directory = directory.path().join("keys");
    write_credentials(&CREDENTIALS, &directory).unwrap();
    let variables = write_app(&local, &directory).unwrap();

    let value = |line: &str| line.split_once('=').unwrap().1.trim().to_owned();
    let files = variables.lines().filter(|line| line.contains("_FILE="));
    let files: Vec<_> = files.map(value).collect();
    assert_eq!(files.len(), 2);
    let app = fs::read_to_string(&files[0]).unwrap();
    let keys = app.lines().filter(|line| line.contains("_file = "));
    let keys = keys.map(|line| value(line).trim_matches('"').to_owned());
    let keys: Vec<_> = keys.collect();
    assert_eq!(keys.len(), 4);
    for file in files.iter().chain(&keys) {
        assert!(!fs::read(file).unwrap().is_empty(), "{file}");
    }
    for url in [&local.apns, &local.apns_sandbox, &local.fcm] {
        assert!(app.contains(url.as_str()), "{app}");
    }
}
