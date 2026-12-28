//! The results as Markdown: all details of each scenario, and the tables of the documentation.

use std::fmt::Write;

use serde_json::{Value, json};

use crate::{
    charts::{ChartCell, MetricRow, ScenarioRows, scenario_category, section_charts},
    saturation::is_generator_the_limit,
    scenarios::{Encoding, Load, Metric, Place, Scenario, Workload},
    servers::Server,
    table::{Column, Group, Spread, table, with_separators},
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
        let groups: Vec<_> = own
            .iter()
            .map(|one| {
                let metrics = one.scenario.metrics().into_iter();
                Group {
                    heading: Some(one.scenario.summary()),
                    metrics: metrics.filter(|metric| one.documents(metric)).collect(),
                    columns: one.columns(servers),
                }
            })
            .collect();
        let scenario_rows: Vec<_> = own
            .iter()
            .zip(&groups)
            .map(|(one, group)| ScenarioRows {
                workload: one.scenario.workload,
                category: scenario_category(&one.scenario),
                rows: group
                    .metrics
                    .iter()
                    .map(|metric| MetricRow {
                        label: metric.label,
                        cells: group
                            .columns
                            .iter()
                            .map(|column| {
                                let values = column.runs.iter().filter_map(|run| metric.read(run));
                                Some(ChartCell {
                                    spread: Spread::of(values)?,
                                    is_marked: column.is_marked,
                                })
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect();
        let (setup, part) = section;
        let server_names = names(servers);
        let charts = section_charts(setup, part, &server_names, &scenario_rows);
        let table = table(&server_names, &groups);
        writeln!(text, "## {setup}{part}\n").unwrap();
        for chart in &charts {
            writeln!(text, "{chart}\n").unwrap();
        }
        writeln!(text, "{table}").unwrap();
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

    fn extract_chart_blocks(markdown: &str) -> Vec<Value> {
        let mut blocks = Vec::new();
        let mut current: Option<String> = None;
        for line in markdown.lines() {
            if let Some(buffer) = &mut current {
                if line.trim_end() == "```" {
                    let parsed: Value = serde_json::from_str(buffer)
                        .unwrap_or_else(|error| panic!("invalid chart JSON: {error}\n{buffer}"));
                    blocks.push(parsed);
                    current = None;
                } else {
                    buffer.push_str(line);
                    buffer.push('\n');
                }
            } else if line.trim_end() == "```chart" {
                current = Some(String::new());
            }
        }
        assert!(current.is_none(), "unclosed ```chart fence");
        blocks
    }

    fn assert_valid_chart(chart: &Value) {
        let object = chart.as_object().expect("chart must be a JSON object");
        let title = object
            .get("title")
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !title.trim().is_empty(),
            "chart missing title.text: {chart}"
        );
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !description.trim().is_empty(),
            "chart missing description: {chart}"
        );
        assert!(!object.contains_key("annotations"), "forbidden annotations");
        assert!(
            object
                .get("chart")
                .and_then(Value::as_object)
                .is_none_or(|c| !c.contains_key("toolbar") && !c.contains_key("locales")),
            "forbidden chart.toolbar or chart.locales"
        );
        assert!(
            object
                .get("fill")
                .and_then(Value::as_object)
                .is_none_or(|f| !f.contains_key("image")),
            "forbidden fill.image"
        );
    }

    fn complete_run(scale: f64) -> Value {
        json!({
            "options": { "window_seconds": 10.0, "connections": 1000.0 },
            "deliveries": {
                "expected": 1000.0,
                "lost": 0.0,
                "duplicated": 0.0,
                "in_window": 1000.0 * scale * scale,
                "delivered": 1000.0,
                "achieved_per_second": 100.0 * scale,
            },
            "latency_microseconds": {
                "delivery": { "p50": 500.0 * scale, "p90": 700.0 * scale, "p99": 1200.0 * scale, "p99_9": 2000.0 * scale, "max": 3000.0 * scale },
                "recovery": { "p50": 70_000.0 * scale, "p99": 100_000.0 * scale, "max": 105_000.0 * scale },
                "presence": { "p50": 25.0 * scale, "p99": 40.0 * scale },
                "presence_stats": { "p50": 20.0 * scale, "p99": 30.0 * scale },
                "connect": { "p50": 300.0 * scale, "p99": 600.0 * scale },
                "schedule_delay": { "p99": 10.0 },
            },
            "connections": {
                "per_second": 50_000.0 * scale,
                "in_window": 500_000.0 * scale * scale,
                "pings_in_window": 1000.0,
                "received_messages_in_window": 5_000.0 * scale,
                "received_bytes_in_window": 500_000.0 * scale,
            },
            "recovery": { "recovered": 1000.0, "not_recovered": 0.0, "absent": 0.0, "failed_attempts": 0.0 },
            "channels_with_wrong_presence": 0.0,
            "generator": { "thread_busy_shares": [0.2] },
            "server": {
                "cpu_seconds": { "total": 5.0 * scale },
                "memory_at_window_end": { "anon": 20_000_000.0 },
                "memory_peak": { "anon": 40.0 * 1024.0 * 1024.0 * scale, "sock": 1_000_000.0, "kernel": 1_000_000.0 },
                "memory_per_connection": { "anon": 2048.0 * scale, "sock": 2048.0, "kernel": 1024.0 },
            },
            "redis": {
                "cpu_seconds": { "total": 1.0 * scale },
                "memory_at_window_end": { "anon": 5_000_000.0 },
            },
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
        let text = documentation(&servers(), &all);
        let charts = extract_chart_blocks(&text);
        // 2 charts in "The highest rate" + 3 charts in "The same load".
        assert_eq!(charts.len(), 5, "{text}");
        for chart in &charts {
            assert_valid_chart(chart);
        }

        // First chart is "Messages per second" with generator-limit marker and exact values.
        assert_eq!(charts[0]["title"]["text"], "Messages per second");
        assert_eq!(
            charts[0]["xaxis"]["categories"],
            json!(["One channel (1k subs) *"])
        );
        assert!(
            charts[0]["subtitle"]["text"]
                .as_str()
                .unwrap()
                .contains("* Load generator was busy too.")
        );
        assert_eq!(charts[0]["series"][0]["data"], json!([50_000]));
        assert_eq!(charts[0]["series"][1]["data"], json!([2500]));

        // Each table stays under its section's charts with the exact rows and footnotes.
        assert!(text.contains(
            "| Metric | sous-realtime | Centrifugo | Ratio |\n\
             | --- | --- | --- | --- |\n\
             | **One channel with 1,000 subscribers, at the highest rate** | | | |\n\
             | Messages per second | 50,000 \\* | 2,500 | 20.0 |\n\
             | Deliveries per CPU second | 20 \\* | 20 | 1.00 |\n\
             | Latency at this rate, median | 100 µs \\* | 100 µs | 1.00 |\n\
             | Latency at this rate, 99th percentile | 1.00 ms \\* | 1.00 ms | 1.00 |\n\n\
             \\* The load generator was busy too, so the server may do better.\n\n"
        ));
        assert!(text.contains(
            "| Metric | sous-realtime | Centrifugo | Ratio |\n\
             | --- | --- | --- | --- |\n\
             | **One channel with 1,000 subscribers, 200 messages per second** | | | |\n\
             | Latency, median | 100 µs | 100 µs | 1.00 |\n\
             | Latency, 99th percentile | 1.00 ms | 2.00 ms | 0.50 |\n\
             | Latency, 99.9th percentile | 9.00 ms | 9.00 ms | 1.00 |\n\
             | CPUs used | 0.50 | 0.50 | 1.00 |\n\
             | Lost deliveries | 0 | 3 | 0.00 |\n\n\
             Of 4,000 deliveries in all of these runs, 3 were lost and 0 arrived twice.\n"
        ));
    }

    #[test]
    fn every_section_has_valid_charts_matching_its_table_and_ranges() {
        let mut all = Vec::new();
        for scenario in Scenario::all(false) {
            let make_runs = |s: &Scenario| {
                if s.load == Load::Highest {
                    vec![
                        (
                            0,
                            json!({
                                "highest_rate": 50_000.0,
                                "best": complete_run(1.0),
                                "is_generator_the_limit": s.workload == Workload::Fanout && s.nodes == 1,
                            }),
                        ),
                        (
                            0,
                            json!({
                                "highest_rate": 55_000.0,
                                "best": complete_run(1.1),
                                "is_generator_the_limit": s.workload == Workload::Fanout && s.nodes == 1,
                            }),
                        ),
                        (
                            1,
                            json!({
                                "highest_rate": 2_500.0,
                                "best": complete_run(2.0),
                                "is_generator_the_limit": false,
                            }),
                        ),
                        (
                            1,
                            json!({
                                "highest_rate": 2_700.0,
                                "best": complete_run(2.2),
                                "is_generator_the_limit": false,
                            }),
                        ),
                    ]
                } else {
                    vec![
                        (0, complete_run(1.0)),
                        (0, complete_run(1.2)),
                        (1, complete_run(2.0)),
                        (1, complete_run(2.2)),
                    ]
                }
            };
            let runs = make_runs(&scenario);
            all.push(Measured { scenario, runs });
        }

        let text = documentation(&servers(), &all);
        // Output is deterministic.
        assert_eq!(text, documentation(&servers(), &all));

        let sections: Vec<&str> = text.split("\n## ").collect();
        assert_eq!(sections.len(), 11, "expected 11 single+two-node sections");
        for section in &sections {
            let chart_pos = section.find("```chart").expect("every section has a chart");
            let table_pos = section
                .find("| Metric | sous-realtime |")
                .expect("every section has a table");
            assert!(
                chart_pos < table_pos,
                "chart must precede its table in section:\n{section}"
            );
            let blocks = extract_chart_blocks(section);
            assert!(!blocks.is_empty());
            for block in &blocks {
                assert_valid_chart(block);
                // Min–max ranges appear when runs vary.
                assert!(
                    block["series"][0]["ranges"].is_array(),
                    "expected min-max ranges in {block}"
                );
            }
        }
    }

    #[test]
    fn overlapping_ranges_do_not_claim_a_leader() {
        let one = measured(
            "fanout, light load",
            vec![
                (0, run(800, 0)),
                (0, run(1200, 0)),
                (1, run(900, 0)),
                (1, run(1300, 0)),
            ],
        );
        let text = documentation(&servers(), &[one]);
        let charts = extract_chart_blocks(&text);
        // 99th percentile latency ranges [0.8, 1.2] and [0.9, 1.3] overlap.
        let p99_desc = charts[1]["description"].as_str().unwrap();
        assert!(
            p99_desc.contains("ranges overlap"),
            "overlapping ranges should not name a leader: {p99_desc}"
        );
    }

    fn parse_cell(raw: &str) -> Option<ChartCell> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "-" {
            return None;
        }
        let (body, is_marked) = match trimmed.strip_suffix("\\*") {
            Some(prefix) => (prefix.trim(), true),
            None => (trimmed, false),
        };
        let (main, range_part) = match body.split_once(" (") {
            Some((left, right)) => (left.trim(), Some(right.trim_end_matches(')'))),
            None => (body, None),
        };
        let (num_str, multiplier) = if let Some(n) = main.strip_suffix(" million") {
            (n, 1e6)
        } else if let Some(n) = main.strip_suffix(" MiB") {
            (n, 1024.0 * 1024.0)
        } else if let Some(n) = main.strip_suffix(" KiB") {
            (n, 1024.0)
        } else if let Some(n) = main.strip_suffix(" ms") {
            (n, 1000.0)
        } else if let Some(n) = main.strip_suffix(" µs") {
            (n, 1.0)
        } else if let Some(n) = main.strip_suffix(" s") {
            (n, 1e6)
        } else {
            (main, 1.0)
        };
        let parse_num = |s: &str| -> f64 {
            s.trim()
                .replace(',', "")
                .parse::<f64>()
                .unwrap_or_else(|error| panic!("cannot parse {s:?} in {raw:?}: {error}"))
        };
        let median = parse_num(num_str) * multiplier;
        let (lowest, highest) = match range_part {
            Some(pair) => {
                let (lo, hi) = pair
                    .split_once('–')
                    .unwrap_or_else(|| panic!("expected en-dash range in {raw:?}"));
                (parse_num(lo) * multiplier, parse_num(hi) * multiplier)
            }
            None => (median, median),
        };
        Some(ChartCell {
            spread: Spread {
                median,
                lowest,
                highest,
            },
            is_marked,
        })
    }

    fn scenario_from_summary(summary: &str) -> (Workload, String) {
        if summary.starts_with("20,000 idle connections") {
            return (Workload::Idle, "20,000 idle connections".to_owned());
        }
        if summary.starts_with("Connections that open") {
            return (Workload::Connect, "Open, subscribe and close".to_owned());
        }
        if summary.contains("all clients come back") {
            return (Workload::Recovery, "Reconnect storm".to_owned());
        }
        if summary.contains("server API is asked") {
            return (Workload::Presence, "Presence".to_owned());
        }
        if summary.contains("steps per second") {
            return (Workload::Activity, "1k channels, 5 active".to_owned());
        }
        let highest = summary.ends_with("at the highest rate");
        let rate = summary
            .split(", ")
            .last()
            .unwrap_or("")
            .trim_end_matches(" messages per second");
        if summary.starts_with("One channel") {
            let category = if highest {
                "One channel (1k subs)".to_owned()
            } else {
                format!("1 ch × 1k, {rate}/s")
            };
            (Workload::Fanout, category)
        } else if summary.contains("who publish the messages") {
            let category = if highest {
                "100 ch (publishers)".to_owned()
            } else {
                format!("100 ch pub, {rate}/s")
            };
            (Workload::Publishers, category)
        } else {
            let category = if highest {
                "1,000 channels (10 subs)".to_owned()
            } else {
                format!("1k ch × 10, {rate}/s")
            };
            (Workload::Channels, category)
        }
    }

    fn heading_to_section(heading: &str) -> Option<(&'static str, &'static str)> {
        match heading {
            "## The highest rate" => Some(("", "The highest rate")),
            "## The same load" => Some(("", "The same load")),
            "## Connections" => Some(("", "Connections")),
            "## A reconnect storm" => Some(("", "A reconnect storm")),
            "## Presence" => Some(("", "Presence")),
            "## Activity" => Some(("", "Activity")),
            "### Highest rate with two nodes" => {
                Some(("Two nodes with Redis: ", "The highest rate"))
            }
            "### Same load with two nodes" => Some(("Two nodes with Redis: ", "The same load")),
            "### Reconnect storm with two nodes" => {
                Some(("Two nodes with Redis: ", "A reconnect storm"))
            }
            "### Presence with two nodes" => Some(("Two nodes with Redis: ", "Presence")),
            "### Activity with two nodes" => Some(("Two nodes with Redis: ", "Activity")),
            "### Highest rate with Protobuf" => Some(("Protobuf: ", "The highest rate")),
            "### Same load with Protobuf" => Some(("Protobuf: ", "The same load")),
            _ => None,
        }
    }

    fn parse_comparison_table<'a>(lines: &[&'a str]) -> Vec<ScenarioRows<'a>> {
        let mut scenarios: Vec<ScenarioRows<'a>> = Vec::new();
        for line in lines.iter().skip(2) {
            let cols: Vec<&str> = line
                .trim()
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if cols.len() < 3 {
                continue;
            }
            if let Some(summary) = cols[0]
                .strip_prefix("**")
                .and_then(|s| s.strip_suffix("**"))
            {
                let (workload, category) = scenario_from_summary(summary);
                scenarios.push(ScenarioRows {
                    workload,
                    category,
                    rows: Vec::new(),
                });
            } else if let Some(current) = scenarios.last_mut() {
                current.rows.push(MetricRow {
                    label: cols[0],
                    cells: vec![parse_cell(cols[1]), parse_cell(cols[2])],
                });
            }
        }
        scenarios
    }

    #[test]
    fn performance_page_charts_match_its_tables() {
        let page_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../sous-docs/src/content/docs/sous-realtime/reference/performance.md");
        let content = std::fs::read_to_string(&page_path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", page_path.display()));
        let lines: Vec<&str> = content.lines().collect();

        let mut i = 0;
        let mut current_section: Option<(&str, &str)> = None;
        let mut seen_sections = 0;
        let mut chart_blocks_in_section: Vec<String> = Vec::new();
        let mut output_lines: Vec<String> = Vec::new();
        let update_docs = std::env::var_os("UPDATE_PERFORMANCE_CHARTS").is_some();

        while i < lines.len() {
            let line = lines[i];
            if line.starts_with("## ") || line.starts_with("### ") {
                current_section = heading_to_section(line);
                chart_blocks_in_section.clear();
                output_lines.push(line.to_owned());
                i += 1;
                continue;
            }
            if line.trim_end() == "```chart" {
                let start = i;
                i += 1;
                while i < lines.len() && lines[i].trim_end() != "```" {
                    i += 1;
                }
                let block = lines[start..=i].join("\n");
                chart_blocks_in_section.push(block);
                if !update_docs {
                    output_lines.extend(lines[start..=i].iter().map(|s| (*s).to_owned()));
                } else {
                    // Drop any trailing blank line after an old chart block before re-emitting.
                    if i + 1 < lines.len() && lines[i + 1].is_empty() {
                        i += 1;
                    }
                }
                i += 1;
                continue;
            }
            if line.starts_with("| Metric | sous-realtime | Centrifugo | Ratio |") {
                let (setup, part) = current_section.unwrap_or_else(|| {
                    panic!("comparison table outside known section at line {i}")
                });
                let table_start = i;
                while i < lines.len() && lines[i].starts_with('|') {
                    i += 1;
                }
                let scenarios = parse_comparison_table(&lines[table_start..i]);
                let expected =
                    section_charts(setup, part, &["sous-realtime", "Centrifugo"], &scenarios);
                assert!(!expected.is_empty(), "expected charts for {setup}{part}");
                for block in &expected {
                    let parsed = extract_chart_blocks(block);
                    assert_eq!(parsed.len(), 1);
                    assert_valid_chart(&parsed[0]);
                }
                if update_docs {
                    for block in &expected {
                        output_lines.push(block.clone());
                        output_lines.push(String::new());
                    }
                } else {
                    assert_eq!(
                        chart_blocks_in_section, expected,
                        "charts in performance.md do not match tables for {setup}{part}"
                    );
                }
                output_lines.extend(lines[table_start..i].iter().map(|s| (*s).to_owned()));
                chart_blocks_in_section.clear();
                seen_sections += 1;
                continue;
            }
            output_lines.push(line.to_owned());
            i += 1;
        }

        assert_eq!(seen_sections, 13, "expected all 13 benchmark sections");
        if update_docs {
            let mut rendered = output_lines.join("\n");
            rendered.push('\n');
            std::fs::write(&page_path, rendered).unwrap();
        }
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
