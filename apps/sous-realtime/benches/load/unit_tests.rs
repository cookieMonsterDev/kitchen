//! The unit tests of the load generator, and tests of all of it against a server with known
//! faults.

use std::time::Duration;

use serde_json::Value;

use faulty_server::{Faults, FaultyServer};
use options::Options;

mod faulty_server;
mod frame;
mod http;
mod options;
mod payload;
mod protocol;
mod run;
mod schedule;
mod server_usage;
mod statistics;
mod worker;

fn run_against(faults: Faults, arguments: &str) -> Value {
    let server = FaultyServer::start(faults);
    let line = format!(
        "{arguments} --url http://{} --api-key {} --warm-up 1 --seconds 1 --patience 2",
        server.address,
        faulty_server::API_KEY
    );
    let arguments = line.split_whitespace().map(str::to_owned);
    run::run(Options::from_arguments(arguments).unwrap()).unwrap()
}

/// 100 messages are measured, those with the numbers 100 to 199.
const FANOUT: &str = "fanout --subscribers 3 --rate 100 --api-connections 8";

fn assert_no_faults(scenario: &str) {
    let result = run_against(Faults::default(), scenario);
    let deliveries = &result["deliveries"];
    assert_eq!(result["messages"]["sent"], 100, "{result:#}");
    assert_eq!(deliveries["offered_per_second"], 300, "{result:#}");
    assert_eq!(deliveries["expected"], 300, "{result:#}");
    assert_eq!(deliveries["delivered"], 300, "{result:#}");
    for fault in ["lost", "duplicated", "misrouted"] {
        assert_eq!(deliveries[fault], 0, "{result:#}");
    }
    assert_eq!(result["latency_microseconds"]["delivery"]["count"], 300);
    assert_eq!(result["problems"], serde_json::json!({}));
}

#[test]
fn reports_no_faults_of_one_channel() {
    assert_no_faults(FANOUT);
}

#[test]
fn reports_no_faults_of_many_channels() {
    assert_no_faults("channels --channels 10 --subscribers 3 --rate 100");
}

#[test]
fn reports_no_faults_when_subscribers_publish() {
    assert_no_faults("publishers --channels 10 --subscribers 3 --rate 100 --threads 3");
}

#[test]
fn detects_lost_messages() {
    let faults = Faults {
        is_lost: |number| number % 50 == 7,
        ..Faults::default()
    };
    let result = run_against(faults, FANOUT);
    assert_eq!(result["deliveries"]["lost"], 2 * 3, "{result:#}");
    assert_eq!(result["deliveries"]["delivered"], 98 * 3, "{result:#}");
}

#[test]
fn detects_duplicated_messages() {
    let faults = Faults {
        is_duplicated: |number| number % 50 == 7,
        ..Faults::default()
    };
    let result = run_against(faults, FANOUT);
    // Also those of the warm-up.
    assert_eq!(result["deliveries"]["duplicated"], 4 * 3, "{result:#}");
    assert_eq!(result["deliveries"]["delivered"], 100 * 3, "{result:#}");
    assert_eq!(result["deliveries"]["lost"], 0, "{result:#}");
}

#[test]
fn measures_the_delay_of_the_server() {
    let faults = Faults {
        delay: Duration::from_millis(30),
        ..Faults::default()
    };
    let result = run_against(faults, FANOUT);
    let latency = &result["latency_microseconds"]["delivery"];
    let [median, highest] = ["p50", "max"].map(|name| latency[name].as_u64().unwrap());
    assert!((30_000..60_000).contains(&median), "{result:#}");
    assert!(highest >= median, "{result:#}");
}

#[test]
fn counts_the_wait_for_a_free_connection_as_latency() {
    // One connection answers at most 83 requests per second, so the messages after the
    // warm-up are at least 200 ms late, and the latency has that too.
    let faults = Faults {
        delay: Duration::from_millis(12),
        ..Faults::default()
    };
    let scenario = "fanout --subscribers 1 --rate 100 --api-connections 1";
    let result = run_against(faults, scenario);
    for name in ["schedule_delay", "delivery"] {
        let latency = &result["latency_microseconds"][name];
        assert!(latency["p50"].as_u64().unwrap() > 200_000, "{result:#}");
    }
    let achieved = result["deliveries"]["achieved_per_second"]
        .as_f64()
        .unwrap();
    assert!((20.0..=84.0).contains(&achieved), "{result:#}");
}

#[test]
fn reports_connections_that_the_server_closes() {
    let faults = Faults {
        closes_after: Some(150),
        ..Faults::default()
    };
    let result = run_against(faults, FANOUT);
    let problems = &result["problems"];
    assert_eq!(
        problems["the server closed with 3008 slow"], 3,
        "{result:#}"
    );
    assert_eq!(result["deliveries"]["lost"], 49 * 3, "{result:#}");
}

#[test]
fn holds_idle_connections_and_answers_pings() {
    let result = run_against(Faults::default(), "idle --connections 20");
    // The server closes connections that do not answer.
    assert_eq!(result["problems"], serde_json::json!({}));
    let pings = result["connections"]["pings_in_window"].as_u64().unwrap();
    assert!((60..=220).contains(&pings), "{result:#}");
}

#[test]
fn replaces_connections_as_fast_as_the_server_allows() {
    let result = run_against(Faults::default(), "connect --in-progress 4 --channels 3");
    assert!(
        result["connections"]["in_window"].as_u64().unwrap() > 10,
        "{result:#}"
    );
    assert_eq!(result["connections"]["failed"], 0, "{result:#}");
    assert_eq!(result["problems"], serde_json::json!({}));
}
