//! The results as Markdown: all details of each scenario, and the tables of the documentation.

use std::fmt::Write;

use serde_json::{Value, json};

use crate::{
    saturation::is_generator_the_limit,
    scenarios::{Encoding, Load, Metric, Place, Scenario, Workload},
    servers::Server,
    table::{Column, Group, table, with_separators},
};

/// The results of all servers in one scenario.
pub struct Measured {
    pub scenario: Scenario,
    /// The number of the server and the result of each run. That of a failed one has an `error`.
    pub runs: Vec<(usize, Value)>,
}

/// The parts of the documentation in their order, for each of the setups.
const PARTS: [&str; 6] = [
    "The highest rate",
    "The same load",
    "Connections",
    "A reconnect storm",
    "Presence",
    "Activity",
];
const SETUPS: [&str; 4] = [
    "",
    "Two nodes with Redis: ",
    "Protobuf: ",
    "Two nodes with Redis and Protobuf: ",
];

fn setup(scenario: &Scenario) -> &'static str {
    match (scenario.nodes > 1, scenario.encoding) {
        (false, Encoding::Json) => "",
        (true, Encoding::Json) => "Two nodes with Redis: ",
        (false, Encoding::Protobuf) => "Protobuf: ",
        (true, Encoding::Protobuf) => "Two nodes with Redis and Protobuf: ",
    }
}

fn part(scenario: &Scenario) -> &'static str {
    match scenario.workload {
        _ if scenario.load == Load::Highest => "The highest rate",
        Workload::Fanout | Workload::Channels | Workload::Publishers => "The same load",
        Workload::Idle | Workload::Connect => "Connections",
        Workload::Recovery => "A reconnect storm",
        Workload::Presence => "Presence",
        Workload::Activity => "Activity",
    }
}

/// The tables of the documentation, with only the metrics that matter there, and what became of the
/// messages.
pub fn documentation(servers: &[Server], measured: &[Measured]) -> String {
    let mut text = String::new();
    let sections = SETUPS
        .iter()
        .flat_map(|setup| PARTS.iter().map(move |part| (*setup, *part)));
    for section in sections {
        let is_own = |one: &&Measured| (setup(&one.scenario), part(&one.scenario)) == section;
        let own: Vec<_> = measured.iter().filter(is_own).collect();
        if own.is_empty() {
            continue;
        }
        let groups = own.iter().map(|one| {
            let metrics = one.scenario.metrics().into_iter();
            Group {
                heading: Some(one.scenario.summary()),
                metrics: metrics.filter(|metric| one.documents(metric)).collect(),
                columns: one.columns(servers),
            }
        });
        let groups: Vec<_> = groups.collect();
        let (setup, part) = section;
        let table = table(&names(servers), &groups);
        writeln!(text, "## {setup}{part}\n\n{table}").unwrap();
        let is_marked = |group: &Group| group.columns.iter().any(|column| column.is_marked);
        if groups.iter().any(is_marked) {
            text += "\\* The load generator was busy too, so the server may do better.\n\n";
        }
        for one in own {
            for (index, server) in servers.iter().enumerate() {
                let failed = one.runs_of(index).filter(|run| has_failed(run)).count();
                if failed > 0 {
                    let (summary, name) = (one.scenario.summary(), server.name());
                    let all = one.runs_of(index).count();
                    writeln!(
                        text,
                        "**{summary}:** {failed} of {all} runs of {name} failed.\n"
                    )
                    .unwrap();
                }
            }
        }
    }
    text + &losses(measured)
}

/// Counts the deliveries of all runs. Where some were lost or duplicated, the tables say so too.
fn losses(measured: &[Measured]) -> String {
    let results = measured.iter().flat_map(|one| &one.runs);
    // A search ends above the rate that is shown, so what is lost there is no failure.
    let runs = results.map(|(_, result)| result.get("best").unwrap_or(result));
    let runs: Vec<_> = runs.collect();
    let count = |field| {
        let counts = runs
            .iter()
            .filter_map(|run| run["deliveries"][field].as_f64());
        with_separators(counts.sum(), 0)
    };
    format!(
        "Of {} deliveries in all of these runs, {} were lost and {} arrived twice.\n",
        count("expected"),
        count("lost"),
        count("duplicated")
    )
}

impl Measured {
    /// Everything that is known about the scenario.
    pub fn details(&self, servers: &[Server]) -> String {
        let scenario = &self.scenario;
        let group = Group {
            heading: None,
            metrics: scenario.metrics(),
            columns: self.columns(servers),
        };
        let mut text = format!(
            "### {}: {}\n\n{}, `{}`\n\n{}",
            scenario.title(),
            scenario.description,
            scenario.encoding.name(),
            scenario.arguments().join(" "),
            table(&names(servers), &[group]),
        );
        let warnings = self.runs.iter().filter_map(|(server, run)| {
            let warning = warning(run)?;
            Some(format!("- {}: {warning}\n", servers[*server].name()))
        });
        let warnings: String = warnings.collect();
        if !warnings.is_empty() {
            write!(text, "\n{warnings}").unwrap();
        }
        text
    }

    fn runs_of(&self, server: usize) -> impl Iterator<Item = &Value> {
        let own = self.runs.iter().filter(move |(other, _)| *other == server);
        own.map(|(_, run)| run)
    }

    fn columns(&self, servers: &[Server]) -> Vec<Column<'_>> {
        let columns = (0..servers.len()).map(|server| Column {
            runs: self.runs_of(server).collect(),
            is_marked: self.runs_of(server).any(is_generator_the_limit),
        });
        columns.collect()
    }

    fn documents(&self, metric: &Metric) -> bool {
        match metric.place {
            Place::Details => false,
            Place::Documentation => true,
            Place::DocumentationUnlessZero => {
                let mut values = self.runs.iter().filter_map(|(_, run)| metric.read(run));
                values.any(|value| value != 0.0)
            }
        }
    }
}

fn names(servers: &[Server]) -> Vec<&str> {
    servers.iter().map(Server::name).collect()
}

fn has_failed(run: &Value) -> bool {
    run["error"].is_string()
}

fn warning(run: &Value) -> Option<String> {
    if let Some(error) = run["error"].as_str() {
        return Some(format!("a run has failed: {error}"));
    }
    if is_generator_the_limit(run) {
        return Some("the generator was busy too, so the server may do better".to_owned());
    }
    let problems = run["problems"].as_object()?;
    (!problems.is_empty()).then(|| json!(problems).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers() -> Vec<Server> {
        ["sous-realtime", "centrifugo"]
            .map(|label| Server::parse(label).unwrap())
            .into()
    }

    fn measured(title: &str, runs: Vec<(usize, Value)>) -> Measured {
        let mut all = Scenario::all(false).into_iter();
        let scenario = all.find(|scenario| scenario.title() == title);
        Measured {
            scenario: scenario.unwrap(),
            runs,
        }
    }

    fn run(p99: u64, lost: u64) -> Value {
        json!({
            "options": { "window_seconds": 10 },
            "deliveries": { "expected": 1000, "lost": lost, "duplicated": 0, "in_window": 100 },
            "latency_microseconds": { "delivery": { "p50": 100, "p99": p99, "p99_9": 9000 } },
            "generator": { "thread_busy_shares": [0.2] },
            "server": { "cpu_seconds": { "total": 5.0 } },
            "problems": {},
        })
    }

    #[test]
    fn the_documentation_has_a_section_for_each_kind_of_scenario() {
        let search = |rate, is_generator_the_limit| {
            json!({
                "highest_rate": rate,
                "best": run(1000, 0),
                "is_generator_the_limit": is_generator_the_limit,
            })
        };
        let all = [
            measured(
                "fanout, light load",
                vec![(0, run(1000, 0)), (1, run(2000, 3))],
            ),
            measured(
                "fanout, highest rate",
                vec![(0, search(50_000, true)), (1, search(2500, false))],
            ),
        ];
        assert_eq!(
            documentation(&servers(), &all),
            "## The highest rate\n\n\
             | | sous-realtime | Centrifugo | Ratio |\n\
             | --- | --- | --- | --- |\n\
             | **One channel with 1,000 subscribers, at the highest rate** | | | |\n\
             | Messages per second | 50,000 \\* | 2,500 | 20.0 |\n\
             | Deliveries per CPU second | 20 \\* | 20 | 1.00 |\n\
             | Latency at this rate, median | 100 µs \\* | 100 µs | 1.00 |\n\
             | Latency at this rate, 99th percentile | 1.00 ms \\* | 1.00 ms | 1.00 |\n\n\
             \\* The load generator was busy too, so the server may do better.\n\n\
             ## The same load\n\n\
             | | sous-realtime | Centrifugo | Ratio |\n\
             | --- | --- | --- | --- |\n\
             | **One channel with 1,000 subscribers, 200 messages per second** | | | |\n\
             | Latency, median | 100 µs | 100 µs | 1.00 |\n\
             | Latency, 99th percentile | 1.00 ms | 2.00 ms | 0.50 |\n\
             | Latency, 99.9th percentile | 9.00 ms | 9.00 ms | 1.00 |\n\
             | CPUs used | 0.50 | 0.50 | 1.00 |\n\
             | Lost deliveries | 0 | 3 | 0.00 |\n\n\
             Of 4,000 deliveries in all of these runs, 3 were lost and 0 arrived twice.\n"
        );
    }

    #[test]
    fn messages_that_arrive_twice_are_not_hidden() {
        let mut twice = run(1000, 0);
        twice["deliveries"]["duplicated"] = json!(7);
        for (title, result) in [
            ("channels, light load", twice.clone()),
            (
                "channels, highest rate",
                json!({ "highest_rate": 50, "best": twice }),
            ),
        ] {
            let text = documentation(&servers(), &[measured(title, vec![(0, result)])]);
            assert!(
                text.contains("| Duplicated deliveries | 7 | - | - |"),
                "{text}"
            );
            assert!(text.contains(" 0 were lost and 7 arrived twice."), "{text}");
        }
    }

    #[test]
    fn failed_runs_are_not_hidden() {
        let failed = json!({ "error": "it crashed" });
        let one = measured("presence", vec![(0, run(1000, 0)), (1, failed)]);
        let text = documentation(&servers(), std::slice::from_ref(&one));
        assert!(text.contains("1 of 1 runs of Centrifugo failed."), "{text}");
        let details = one.details(&servers());
        assert!(
            details.contains("- Centrifugo: a run has failed: it crashed\n"),
            "{details}"
        );
    }

    #[test]
    fn every_scenario_has_a_place_in_the_documentation() {
        for mut scenario in Scenario::all(false) {
            for encoding in [Encoding::Json, Encoding::Protobuf] {
                scenario.encoding = encoding;
                assert!(SETUPS.contains(&setup(&scenario)));
                assert!(PARTS.contains(&part(&scenario)));
                let metrics = scenario.metrics().into_iter();
                let documented = metrics.filter(|metric| metric.place == Place::Documentation);
                assert!(documented.count() >= 3, "{}", scenario.title());
            }
        }
    }
}
