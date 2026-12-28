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
mod presence;
mod protocol;
mod run;
mod schedule;
mod server_usage;
mod statistics;
mod worker;

fn run_against(faults: Faults, arguments: &str) -> Value {
    let server = FaultyServer::start(faults);
    run_with(&[server], arguments)
}

fn run_with(nodes: &[FaultyServer], arguments: &str) -> Value {
    let urls = nodes.iter().map(|node| format!("http://{}", node.address));
    let urls = urls.collect::<Vec<_>>().join(",");
    let (scenario, options) = arguments.split_once(' ').unwrap();
    let line = format!(
        "{scenario} --url {urls} --api-key {} --warm-up 1 --seconds 1 --patience 2 {options}",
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

#[test]
fn spreads_the_clients_over_the_nodes() {
    // They do not share anything, so what is published on the first is lost for the second.
    let nodes = [Faults::default(); 2].map(FaultyServer::start);
    let result = run_with(&nodes, "fanout --subscribers 5 --rate 100");
    assert_eq!(result["deliveries"]["delivered"], 100 * 3, "{result:#}");
    assert_eq!(result["deliveries"]["lost"], 100 * 2, "{result:#}");
}

const RECOVERY: &str =
    "recovery --channels 4 --subscribers 5 --rate 100 --seconds 2 --outage 1 --in-progress 8";

#[test]
fn clients_recover_what_they_missed() {
    let result = run_against(Faults::default(), RECOVERY);
    let recovery = serde_json::json!({
        "recovered": 20, "not_recovered": 0, "absent": 0, "failed_attempts": 0
    });
    assert_eq!(result["recovery"], recovery, "{result:#}");
    assert_eq!(result["latency_microseconds"]["recovery"]["count"], 20);
    let deliveries = &result["deliveries"];
    assert_eq!(deliveries["expected"], 200 * 5, "{result:#}");
    for fault in ["lost", "duplicated", "misrouted"] {
        assert_eq!(deliveries[fault], 0, "{result:#}");
    }
    assert_eq!(result["problems"], serde_json::json!({}));
}

#[test]
fn reports_clients_that_did_not_recover() {
    let faults = Faults {
        forgets_history: true,
        ..Faults::default()
    };
    let result = run_against(faults, RECOVERY);
    assert_eq!(result["recovery"]["recovered"], 0, "{result:#}");
    assert_eq!(result["recovery"]["not_recovered"], 20, "{result:#}");
    // Those of the second without connections, and maybe one more.
    let lost = result["deliveries"]["lost"].as_u64().unwrap();
    assert!((100 * 5..150 * 5).contains(&lost), "{result:#}");
}

#[test]
fn clients_that_are_refused_come_back_later() {
    let faults = Faults {
        refused_returns: 6,
        ..Faults::default()
    };
    let result = run_against(faults, RECOVERY);
    assert_eq!(result["recovery"]["recovered"], 20, "{result:#}");
    assert_eq!(result["recovery"]["failed_attempts"], 6, "{result:#}");
    assert_eq!(result["deliveries"]["lost"], 0, "{result:#}");
    let slowest = &result["latency_microseconds"]["recovery"]["max"];
    assert!(slowest.as_u64().unwrap() >= 500_000, "{result:#}");
}

const PRESENCE: &str =
    "presence --channels 3 --subscribers 4 --rate 100 --presence-reads 100 --patience 1";

#[test]
fn checks_who_is_present() {
    let result = run_against(Faults::default(), PRESENCE);
    assert_eq!(result["channels_with_wrong_presence"], 0, "{result:#}");
    assert_eq!(result["deliveries"]["delivered"], 100, "{result:#}");
    assert_eq!(result["deliveries"]["lost"], 0, "{result:#}");
    let reads = ["presence", "presence_stats"].map(|name| {
        let latency = &result["latency_microseconds"][name];
        latency["count"].as_u64().unwrap()
    });
    assert_eq!(reads, [50, 50], "{result:#}");
    assert_eq!(result["problems"], serde_json::json!({}));
}

#[test]
fn detects_a_wrong_presence() {
    let faults = Faults {
        has_stale_presence: true,
        ..Faults::default()
    };
    let result = run_against(faults, PRESENCE);
    assert_eq!(result["channels_with_wrong_presence"], 3, "{result:#}");
}

/// Each of the 6 clients takes a step every 300 ms.
const ACTIVITY: &str = "activity --activity publications --channels 3 --subscribers 4 --active 2 \
                        --rate 20 --payload 43";

#[test]
fn renewals_of_an_activity_are_no_faults() {
    let result = run_against(Faults::default(), ACTIVITY);
    let deliveries = &result["deliveries"];
    assert!(deliveries["expected"].as_u64().unwrap() >= 40, "{result:#}");
    for fault in ["lost", "duplicated", "misrouted"] {
        assert_eq!(deliveries[fault], 0, "{result:#}");
    }
    // Four receivers of each step, and the answer to the client that takes it.
    let received = &result["connections"]["received_messages_in_window"];
    assert!(
        (90..=110).contains(&received.as_u64().unwrap()),
        "{result:#}"
    );
    assert_eq!(result["problems"], serde_json::json!({}));
}

#[test]
fn detects_an_activity_that_nobody_hears_of() {
    let faults = Faults {
        is_lost: |number| number >= 20,
        ..Faults::default()
    };
    let result = run_against(faults, ACTIVITY);
    assert!(
        result["deliveries"]["lost"].as_u64().unwrap() > 0,
        "{result:#}"
    );
}
