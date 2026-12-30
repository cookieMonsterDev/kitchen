//! The results as Markdown: all details of each scenario, the tables of the documentation, and the
//! targets.

use std::fmt::Write;

use serde_json::Value;

use crate::{
    limit::{P99_LIMIT_MS, is_other_busy},
    scenarios::{Load, Scenario, TARGET_RATE},
    servers::Server,
    table::{Column, Metric, Unit, table, with_separators},
};

/// sous-push is to send this many times as much as Gorush for the same CPU time.
const TARGET_RATIO: f64 = 2.0;

const TARGET_MEMORY_BYTES: f64 = 150e6;

const TARGET_URGENT_P99_US: f64 = 1e6;

/// The results of all servers in one scenario.
pub struct Measured {
    pub scenario: Scenario,
    /// The number of the server and the result of each run. That of a failed one has an `error`.
    pub runs: Vec<(usize, Value)>,
}

/// The run that the metrics are about. That of a search is the one with the highest rate.
fn measured(result: &Value) -> &Value {
    result.get("best").unwrap_or(result)
}

fn number(result: &Value, path: &str) -> Option<f64> {
    measured(result).pointer(path)?.as_f64()
}

/// Of the server, and of its database if it has one.
fn cpu_us(result: &Value) -> Option<f64> {
    let server = number(result, "/usage/server/cpu_us_per_delivery")?;
    let database = number(result, "/usage/database/cpu_us_per_delivery");
    Some(server + database.unwrap_or_default())
}

fn per_cpu_second(result: &Value) -> Option<f64> {
    cpu_us(result).map(|cpu_us| 1e6 / cpu_us)
}

const PER_CPU_SECOND: Metric = Metric {
    label: "Messages for each second of CPU time",
    unit: Unit::Count,
    read: per_cpu_second,
};

/// What the documentation shows.
const MAIN_METRICS: [Metric; 11] = [
    Metric {
        label: "Highest rate",
        unit: Unit::Count,
        read: |result| result["highest_rate"].as_f64(),
    },
    Metric {
        label: "Messages in a second",
        unit: Unit::Count,
        read: |result| number(result, "/deliveries/per_second"),
    },
    Metric {
        label: "Time to the provider, median",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/main/p50_us"),
    },
    Metric {
        label: "Time to the provider, p99",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/main/p99_us"),
    },
    Metric {
        label: "Urgent messages, median",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/urgent/p50_us"),
    },
    Metric {
        label: "Urgent messages, p99",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/urgent/p99_us"),
    },
    Metric {
        label: "Urgent messages, highest",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/urgent/highest_us"),
    },
    Metric {
        label: "CPU time of a message",
        unit: Unit::Microseconds,
        read: cpu_us,
    },
    PER_CPU_SECOND,
    Metric {
        label: "Of these, of the database",
        unit: Unit::Microseconds,
        read: |result| number(result, "/usage/database/cpu_us_per_delivery"),
    },
    Metric {
        label: "Highest memory",
        unit: Unit::Bytes,
        read: |result| number(result, "/usage/server/peak_memory_bytes"),
    },
];

const OTHER_METRICS: [Metric; 13] = [
    Metric {
        label: "Time to the provider, p99.9",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/main/p999_us"),
    },
    Metric {
        label: "Time to the provider, highest",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/main/highest_us"),
    },
    Metric {
        label: "Answer of the API, median",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/answers/p50_us"),
    },
    Metric {
        label: "Answer of the API, p99",
        unit: Unit::Microseconds,
        read: |result| number(result, "/latencies/answers/p99_us"),
    },
    Metric {
        label: "Memory with cached files",
        unit: Unit::Bytes,
        read: |result| number(result, "/usage/server/peak_memory_with_files_bytes"),
    },
    Metric {
        label: "Memory of the database",
        unit: Unit::Bytes,
        read: |result| number(result, "/usage/database/peak_memory_bytes"),
    },
    Metric {
        label: "Lost",
        unit: Unit::Count,
        read: |result| number(result, "/deliveries/lost"),
    },
    Metric {
        label: "Arrived again",
        unit: Unit::Count,
        read: |result| number(result, "/deliveries/repeated"),
    },
    Metric {
        label: "To devices that are gone",
        unit: Unit::Count,
        read: |result| number(result, "/deliveries/gone"),
    },
    Metric {
        label: "New connections to the provider",
        unit: Unit::Count,
        read: |result| number(result, "/simulator/connections"),
    },
    Metric {
        label: "CPUs of the server in use",
        unit: Unit::Percent,
        read: |result| number(result, "/usage/server/busy_share"),
    },
    Metric {
        label: "CPUs of the simulated providers in use",
        unit: Unit::Percent,
        read: |result| number(result, "/usage/simulator/busy_share"),
    },
    Metric {
        label: "CPUs of the generator in use",
        unit: Unit::Percent,
        read: |result| number(result, "/usage/generator/busy_share"),
    },
];

/// The tables of the documentation, and the targets.
pub fn documentation(servers: &[Server], all: &[Measured]) -> String {
    let mut text = String::new();
    for measured in all {
        let columns = measured.columns(servers);
        writeln!(text, "**{}**\n", measured.scenario.description).unwrap();
        writeln!(text, "{}", table(&columns, &MAIN_METRICS)).unwrap();
        if columns.iter().any(|column| column.is_marked) {
            text += "\\* The simulated providers or the generator were busy, so the server may do \
                     better.\n\n";
        }
        if measured.scenario.load == Load::Highest {
            writeln!(
                text,
                "A rate counts when nothing is lost and 99% of the messages reach the provider within \
                 {P99_LIMIT_MS} ms.\n"
            )
            .unwrap();
        }
        for (name, count, failed) in measured.failures(servers) {
            writeln!(text, "{failed} of {count} runs of {name} failed.\n").unwrap();
        }
    }
    text + &targets(servers, all) + "\n" + &losses(servers, all)
}

/// Every target with what was measured, by the medians. Losses are those of all runs.
fn targets(servers: &[Server], all: &[Measured]) -> String {
    let mut text = "| Target | Measured | Met |\n| --- | --- | --- |\n".to_owned();
    let mut add = |target: String, measured: String, is_met: bool| {
        let is_met = if is_met { "yes" } else { "**no**" };
        writeln!(text, "| {target} | {measured} | {is_met} |").unwrap();
    };
    for measured in all {
        let scenario = &measured.scenario;
        let columns = measured.columns(servers);
        let median = |index: usize, read| {
            let metric = Metric {
                label: "",
                unit: Unit::Count,
                read,
            };
            columns[index].spread(&metric).map(|spread| spread.median)
        };
        let own = measured.servers(servers);
        for (index, server) in own.iter().enumerate() {
            if server.is_gorush() {
                continue;
            }
            let name = format!("{}, `{}`", server.name(), scenario.name);
            if scenario.load == Load::Rate(TARGET_RATE)
                && let Some(rate) = median(index, |result| number(result, "/deliveries/per_second"))
            {
                // Each run counts, because a median would hide the losses of a few.
                let runs = columns[index].runs.iter();
                let lost = runs.filter_map(|run| number(run, "/deliveries/lost"));
                let lost: f64 = lost.sum();
                let target = with_separators(TARGET_RATE as f64, 0);
                let count = with_separators(rate, 0);
                // The last messages need some time to arrive.
                let is_met = rate >= 0.99 * TARGET_RATE as f64 && lost == 0.0;
                add(
                    format!("{name}: {target} messages in a second, none lost"),
                    format!("{count}, {lost} lost"),
                    is_met,
                );
            }
            if let Some(memory) = median(index, |result| {
                number(result, "/usage/server/peak_memory_bytes")
            }) {
                let target = Unit::Bytes.describe(TARGET_MEMORY_BYTES);
                add(
                    format!("{name}: at most {target} of memory"),
                    Unit::Bytes.describe(memory),
                    memory <= TARGET_MEMORY_BYTES,
                );
            }
            if let Some(p99) = median(index, |result| number(result, "/latencies/urgent/p99_us")) {
                let target = Unit::Microseconds.describe(TARGET_URGENT_P99_US);
                add(
                    format!("{name}: 99% of the urgent messages within {target}"),
                    Unit::Microseconds.describe(p99),
                    p99 <= TARGET_URGENT_P99_US,
                );
            }
            let of_gorush = own
                .iter()
                .enumerate()
                .filter(|(_, other)| other.is_gorush());
            let of_gorush = of_gorush.filter_map(|(other, _)| median(other, per_cpu_second));
            let best_gorush = of_gorush.max_by(f64::total_cmp);
            if let Some((own, gorush)) = median(index, per_cpu_second).zip(best_gorush) {
                let ratio = own / gorush;
                add(
                    format!(
                        "{name}: {TARGET_RATIO} times the messages of Gorush for the same CPU time"
                    ),
                    format!("{ratio:.2} times"),
                    ratio >= TARGET_RATIO,
                );
            }
        }
    }
    text
}

/// What became of the messages in all runs together.
fn losses(servers: &[Server], all: &[Measured]) -> String {
    let mut text = String::new();
    for (index, server) in servers.iter().enumerate() {
        let runs = all.iter().flat_map(|measured| measured.runs_of(index));
        let runs: Vec<_> = runs.collect();
        let sum = |path| {
            let values = runs.iter().filter_map(|run| number(run, path));
            with_separators(values.sum(), 0)
        };
        writeln!(
            text,
            "- {}: of {} messages in all of these runs, {} were lost and {} arrived again.",
            server.name(),
            sum("/deliveries/expected"),
            sum("/deliveries/lost"),
            sum("/deliveries/repeated"),
        )
        .unwrap();
    }
    text
}

impl Measured {
    /// Everything that is known about the scenario.
    pub fn details(&self, servers: &[Server]) -> String {
        let scenario = &self.scenario;
        let columns = self.columns(servers);
        let metrics: Vec<_> = MAIN_METRICS.into_iter().chain(OTHER_METRICS).collect();
        let mut text = format!(
            "### {}: {}\n\n`{}`\n\n{}",
            scenario.name,
            scenario.description,
            scenario.arguments().join(" "),
            table(&columns, &metrics),
        );
        let warnings = self
            .runs
            .iter()
            .flat_map(|(server, result)| warnings(result).map(move |text| (*server, text)));
        let warnings =
            warnings.map(|(server, text)| format!("\n- {}: {text}", servers[server].name()));
        let warnings: String = warnings.collect();
        if !warnings.is_empty() {
            writeln!(text, "{warnings}").unwrap();
        }
        text
    }

    /// Those that can run it.
    fn servers<'a>(&self, servers: &'a [Server]) -> Vec<&'a Server> {
        let able = servers
            .iter()
            .filter(|server| server.can_run(&self.scenario));
        able.collect()
    }

    fn runs_of(&self, server: usize) -> impl Iterator<Item = &Value> {
        let own = self.runs.iter().filter(move |(other, _)| *other == server);
        own.map(|(_, run)| run)
    }

    fn columns<'a>(&'a self, servers: &'a [Server]) -> Vec<Column<'a>> {
        let able = servers.iter().enumerate();
        let able = able.filter(|(_, server)| server.can_run(&self.scenario));
        let columns = able.map(|(index, server)| Column {
            name: server.name(),
            runs: self.runs_of(index).collect(),
            is_marked: self.runs_of(index).any(is_other_busy),
        });
        columns.collect()
    }

    /// The name, the number of runs and that of failed ones, for each server that has some.
    fn failures<'a>(&self, servers: &'a [Server]) -> Vec<(&'a str, usize, usize)> {
        let failures = servers.iter().enumerate().map(|(index, server)| {
            let failed = self.runs_of(index).filter(|run| run["error"].is_string());
            (server.name(), self.runs_of(index).count(), failed.count())
        });
        failures.filter(|(.., failed)| *failed > 0).collect()
    }
}

/// What a reader of the result should know.
fn warnings(result: &Value) -> impl Iterator<Item = String> {
    let run = measured(result);
    let error = result["error"].as_str();
    let error = error.map(|error| format!("a run has failed: {error}"));
    let is_other_busy = is_other_busy(result);
    let busy =
        is_other_busy.then(|| "the simulated providers or the generator were busy".to_owned());
    let problems = run["problems"].as_array().into_iter().flatten();
    let problems = problems.map(|problem| problem.as_str().unwrap_or_default().to_owned());
    let notes = run["simulator"]["notes"].as_array().into_iter().flatten();
    let notes = notes.map(|note| format!("{} wrong requests: {}", note["count"], note["text"]));
    let warnings = error.into_iter().chain(busy).chain(problems).chain(notes);
    warnings.collect::<Vec<_>>().into_iter()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn servers() -> Vec<Server> {
        ["sous-push", "sous-push-postgres", "gorush", "gorush-grpc"]
            .map(|label| Server::parse(label).unwrap())
            .into()
    }

    fn scenario(name: &str) -> Scenario {
        let mut all = Scenario::all(false).into_iter();
        all.find(|scenario| scenario.name == name).unwrap()
    }

    fn run(cpu_us: f64, database_us: Option<f64>, lost: u64) -> Value {
        let mut run = json!({
            "deliveries": { "expected": 1000, "lost": lost, "repeated": 0, "per_second": 9999.0 },
            "latencies": { "main": { "p50_us": 900, "p99_us": 2500 } },
            "usage": { "server": { "cpu_us_per_delivery": cpu_us, "peak_memory_bytes": 90e6 } },
            "simulator": { "notes": [{ "service": "apns", "text": "no topic", "count": 3 }] },
            "problems": [],
        });
        if let Some(cpu_us) = database_us {
            run["usage"]["database"] = json!({ "cpu_us_per_delivery": cpu_us });
        }
        run
    }

    #[test]
    fn compares_with_the_better_gorush_and_counts_the_database() {
        let runs = vec![
            (0, run(10.0, None, 0)),
            (1, run(12.0, Some(8.0), 0)),
            (2, run(30.0, None, 0)),
            (3, run(25.0, None, 0)),
        ];
        let measured = Measured {
            scenario: scenario("gorush-apns-many"),
            runs,
        };
        let text = documentation(&servers(), &[measured]);
        for expected in [
            "| | sous-push, SQLite | sous-push, PostgreSQL | Gorush, HTTP | Gorush, gRPC |",
            "| CPU time of a message | 10.0 µs | 20.0 µs | 30.0 µs | 25.0 µs |",
            "| Messages for each second of CPU time | 100,000 | 50,000 | 33,333 | 40,000 |",
            "| Of these, of the database | - | 8.0 µs | - | - |",
            "for the same CPU time | 2.50 times | yes |",
            "for the same CPU time | 1.25 times | **no** |",
        ] {
            assert!(text.contains(expected), "{expected}\n{text}");
        }
    }

    #[test]
    fn shows_targets_that_are_missed() {
        let mut marked = run(10.0, None, 0);
        marked["usage"]["generator"] = json!({ "busy_share": 0.9 });
        let measured = Measured {
            scenario: scenario("single"),
            runs: vec![
                (0, marked),
                (0, json!({ "error": "no answer" })),
                (1, run(9.0, None, 2)),
                (1, run(9.0, None, 0)),
                (1, run(9.0, None, 0)),
            ],
        };
        let all = [measured];
        let text = documentation(&servers(), &all);
        for expected in [
            "10,000 messages in a second, none lost | 9,999, 0 lost | yes |",
            "10,000 messages in a second, none lost | 9,999, 2 lost | **no** |",
            "at most 150 MB of memory | 90 MB | yes |",
            "10.0 µs \\* |",
            "1 of 2 runs of sous-push, SQLite failed.",
            "- sous-push, PostgreSQL: of 3,000 messages in all of these runs, 2 were lost",
        ] {
            assert!(text.contains(expected), "{expected}\n{text}");
        }
        assert!(!text.contains("| Gorush"), "it cannot run this:\n{text}");
        let details = all[0].details(&servers());
        for expected in [
            "a run has failed: no answer",
            "3 wrong requests: \"no topic\"",
        ] {
            assert!(details.contains(expected), "{expected}\n{details}");
        }
    }
}
