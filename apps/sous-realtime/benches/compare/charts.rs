//! ApexCharts ```` ```chart ```` blocks for `documentation.md`, built from the same spreads as the tables.

use std::fmt::Write;

use serde_json::{Map, Value, json};

use crate::{
    scenarios::{Load, Scenario, Workload},
    table::{Spread, with_separators},
};

/// One measured cell of a server in a scenario: its median/min–max spread and generator-limit flag.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChartCell {
    pub spread: Spread,
    pub is_marked: bool,
}

/// Measured cells for one metric of one scenario, ordered like `servers`.
pub struct MetricRow<'a> {
    pub label: &'a str,
    pub cells: Vec<Option<ChartCell>>,
}

/// One scenario's short category label, workload identity, and documented metric rows.
pub struct ScenarioRows<'a> {
    pub workload: Workload,
    pub category: String,
    pub rows: Vec<MetricRow<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Higher,
    Lower,
}

impl Direction {
    fn phrase(self) -> &'static str {
        match self {
            Self::Higher => "higher is better",
            Self::Lower => "lower is better",
        }
    }

    fn sentence_case(self) -> &'static str {
        match self {
            Self::Higher => "Higher is better.",
            Self::Lower => "Lower is better.",
        }
    }

    fn leader_word(self) -> &'static str {
        match self {
            Self::Higher => "Highest",
            Self::Lower => "Lowest",
        }
    }
}

#[derive(Clone, Copy)]
struct DisplayUnit {
    divisor: f64,
    decimals: usize,
    title_unit: &'static str,
    /// Whether `title_unit` adds information not already in the chart title (e.g. `(ms)`, `(KiB)`).
    append_unit_to_title: bool,
    axis_title: &'static str,
}

struct BarEntry {
    category: String,
    cells: Vec<Option<ChartCell>>,
}

/// Short, 320px-safe category label for a scenario inside a multi-scenario chart.
pub fn scenario_category(scenario: &Scenario) -> String {
    let rate = scenario
        .rate()
        .map(|value| with_separators(value as f64, 0))
        .unwrap_or_default();
    match (scenario.workload, scenario.load) {
        (Workload::Fanout, Load::Highest) => "One channel (1k subs)".to_owned(),
        (Workload::Channels, Load::Highest) => "1,000 channels (10 subs)".to_owned(),
        (Workload::Publishers, Load::Highest) => "100 ch (publishers)".to_owned(),
        (Workload::Fanout, _) => format!("1 ch × 1k, {rate}/s"),
        (Workload::Channels, _) => format!("1k ch × 10, {rate}/s"),
        (Workload::Publishers, _) => format!("100 ch pub, {rate}/s"),
        (Workload::Idle, _) => "20,000 idle connections".to_owned(),
        (Workload::Connect, _) => "Open, subscribe and close".to_owned(),
        (Workload::Recovery, _) => "Reconnect storm".to_owned(),
        (Workload::Presence, _) => "Presence".to_owned(),
        (Workload::Activity, _) => "1k channels, 5 active".to_owned(),
    }
}

/// Writes the fenced ```` ```chart ```` blocks for one section of `documentation.md`.
///
/// `setup` is the human prefix from `report::setup` (empty, `"Two nodes with Redis: "`, …)
/// and `part` is one of `report::PARTS`.
pub fn section_charts(
    setup: &str,
    part: &str,
    servers: &[&str],
    scenarios: &[ScenarioRows<'_>],
) -> Vec<String> {
    let setup_context = setup.trim_end_matches(": ");
    let mut blocks = Vec::new();
    match part {
        "The highest rate" => {
            push_metric_chart(
                &mut blocks,
                setup_context,
                servers,
                scenarios,
                "Messages per second",
                "Messages per second",
                Direction::Higher,
                DisplayUnit {
                    divisor: 1.0,
                    decimals: 0,
                    title_unit: "messages/s",
                    append_unit_to_title: false,
                    axis_title: "messages per second",
                },
            );
            push_metric_chart(
                &mut blocks,
                setup_context,
                servers,
                scenarios,
                "Deliveries per CPU second",
                "Deliveries per CPU second",
                Direction::Higher,
                DisplayUnit {
                    divisor: 1.0,
                    decimals: 0,
                    title_unit: "deliveries/CPU-s",
                    append_unit_to_title: false,
                    axis_title: "deliveries per CPU second",
                },
            );
        }
        "The same load" => {
            push_latency_metric_chart(
                &mut blocks,
                setup_context,
                servers,
                scenarios,
                "Latency, median",
                "Median latency",
            );
            push_latency_metric_chart(
                &mut blocks,
                setup_context,
                servers,
                scenarios,
                "Latency, 99th percentile",
                "99th percentile latency",
            );
            push_metric_chart(
                &mut blocks,
                setup_context,
                servers,
                scenarios,
                "CPUs used",
                "CPUs used",
                Direction::Lower,
                DisplayUnit {
                    divisor: 1.0,
                    decimals: 2,
                    title_unit: "CPUs",
                    append_unit_to_title: false,
                    axis_title: "CPU cores",
                },
            );
        }
        "Connections" => {
            if let Some(idle) = scenarios.iter().find(|one| one.workload == Workload::Idle) {
                push_multi_metric_chart(
                    &mut blocks,
                    setup_context,
                    servers,
                    idle,
                    "Memory per idle connection",
                    Direction::Lower,
                    DisplayUnit {
                        divisor: 1024.0,
                        decimals: 1,
                        title_unit: "KiB",
                        append_unit_to_title: true,
                        axis_title: "KiB per connection",
                    },
                    &[
                        ("Memory, for each", "Total"),
                        ("Memory of the process, for each", "Process"),
                        ("Memory of the system, for each", "System"),
                    ],
                );
            }
            if let Some(connect) = scenarios
                .iter()
                .find(|one| one.workload == Workload::Connect)
            {
                push_multi_metric_chart(
                    &mut blocks,
                    setup_context,
                    servers,
                    connect,
                    "New connections per CPU second",
                    Direction::Higher,
                    DisplayUnit {
                        divisor: 1.0,
                        decimals: 0,
                        title_unit: "connections/CPU-s",
                        append_unit_to_title: false,
                        axis_title: "connections per CPU second",
                    },
                    &[("Per CPU second", "Open, subscribe and close")],
                );
            }
        }
        "A reconnect storm" => {
            if let Some(recovery) = scenarios
                .iter()
                .find(|one| one.workload == Workload::Recovery)
            {
                push_multi_metric_chart(
                    &mut blocks,
                    setup_context,
                    servers,
                    recovery,
                    "Reconnect time",
                    Direction::Lower,
                    DisplayUnit {
                        divisor: 1000.0,
                        decimals: 2,
                        title_unit: "ms",
                        append_unit_to_title: true,
                        axis_title: "milliseconds",
                    },
                    &[
                        ("Time until a client is back, median", "Median"),
                        (
                            "Time until a client is back, 99th percentile",
                            "99th percentile",
                        ),
                        ("Time until the last is back", "Last client"),
                    ],
                );
                push_multi_metric_chart(
                    &mut blocks,
                    setup_context,
                    servers,
                    recovery,
                    "Peak process memory",
                    Direction::Lower,
                    DisplayUnit {
                        divisor: 1024.0 * 1024.0,
                        decimals: 1,
                        title_unit: "MiB",
                        append_unit_to_title: true,
                        axis_title: "MiB",
                    },
                    &[("Highest memory of the process", "Reconnect storm")],
                );
            }
        }
        "Presence" => {
            if let Some(presence) = scenarios
                .iter()
                .find(|one| one.workload == Workload::Presence)
            {
                push_multi_metric_chart(
                    &mut blocks,
                    setup_context,
                    servers,
                    presence,
                    "Presence latency",
                    Direction::Lower,
                    DisplayUnit {
                        divisor: 1.0,
                        decimals: 0,
                        title_unit: "µs",
                        append_unit_to_title: true,
                        axis_title: "microseconds",
                    },
                    &[
                        ("Latency of a change, median", "Change (median)"),
                        ("Latency of a change, 99th percentile", "Change (p99)"),
                        ("Latency of `presence`, median", "presence (median)"),
                        ("Latency of `presence`, 99th percentile", "presence (p99)"),
                        (
                            "Latency of `presence_stats`, median",
                            "presence_stats (median)",
                        ),
                        (
                            "Latency of `presence_stats`, 99th percentile",
                            "presence_stats (p99)",
                        ),
                    ],
                );
            }
        }
        "Activity" => {
            if let Some(activity) = scenarios
                .iter()
                .find(|one| one.workload == Workload::Activity)
            {
                push_multi_metric_chart(
                    &mut blocks,
                    setup_context,
                    servers,
                    activity,
                    "Messages to a client per second",
                    Direction::Lower,
                    DisplayUnit {
                        divisor: 1.0,
                        decimals: 2,
                        title_unit: "messages/s",
                        append_unit_to_title: false,
                        axis_title: "messages per client per second",
                    },
                    &[("Messages to a client per second", "1k channels, 5 active")],
                );
                push_multi_metric_chart(
                    &mut blocks,
                    setup_context,
                    servers,
                    activity,
                    "Time until others know",
                    Direction::Lower,
                    DisplayUnit {
                        divisor: 1000.0,
                        decimals: 3,
                        title_unit: "ms",
                        append_unit_to_title: true,
                        axis_title: "milliseconds",
                    },
                    &[
                        ("Time until others know that it began, median", "Median"),
                        (
                            "Time until others know that it began, 99th percentile",
                            "99th percentile",
                        ),
                    ],
                );
            }
        }
        _ => {}
    }
    blocks
}

#[allow(clippy::too_many_arguments)]
fn push_metric_chart(
    blocks: &mut Vec<String>,
    setup_context: &str,
    servers: &[&str],
    scenarios: &[ScenarioRows<'_>],
    metric_label: &str,
    title: &str,
    direction: Direction,
    unit: DisplayUnit,
) {
    let entries: Vec<_> = scenarios
        .iter()
        .filter_map(|scenario| {
            let row = scenario.rows.iter().find(|row| row.label == metric_label)?;
            row.cells.iter().any(Option::is_some).then(|| BarEntry {
                category: scenario.category.clone(),
                cells: row.cells.clone(),
            })
        })
        .collect();
    if let Some(block) = render_chart(setup_context, servers, title, direction, unit, &entries) {
        blocks.push(block);
    }
}

fn push_latency_metric_chart(
    blocks: &mut Vec<String>,
    setup_context: &str,
    servers: &[&str],
    scenarios: &[ScenarioRows<'_>],
    metric_label: &str,
    title: &str,
) {
    let entries: Vec<_> = scenarios
        .iter()
        .filter_map(|scenario| {
            let row = scenario.rows.iter().find(|row| row.label == metric_label)?;
            row.cells.iter().any(Option::is_some).then(|| BarEntry {
                category: scenario.category.clone(),
                cells: row.cells.clone(),
            })
        })
        .collect();
    let max_us = entries
        .iter()
        .flat_map(|entry| entry.cells.iter().flatten())
        .map(|cell| cell.spread.median)
        .fold(0.0_f64, f64::max);
    let unit = if max_us >= 1000.0 {
        DisplayUnit {
            divisor: 1000.0,
            decimals: 3,
            title_unit: "ms",
            append_unit_to_title: true,
            axis_title: "milliseconds",
        }
    } else {
        DisplayUnit {
            divisor: 1.0,
            decimals: 0,
            title_unit: "µs",
            append_unit_to_title: true,
            axis_title: "microseconds",
        }
    };
    if let Some(block) = render_chart(
        setup_context,
        servers,
        title,
        Direction::Lower,
        unit,
        &entries,
    ) {
        blocks.push(block);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_multi_metric_chart(
    blocks: &mut Vec<String>,
    setup_context: &str,
    servers: &[&str],
    scenario: &ScenarioRows<'_>,
    title: &str,
    direction: Direction,
    unit: DisplayUnit,
    metrics: &[(&str, &str)],
) {
    let entries: Vec<_> = metrics
        .iter()
        .filter_map(|(metric_label, category)| {
            let row = scenario
                .rows
                .iter()
                .find(|row| row.label == *metric_label)?;
            row.cells.iter().any(Option::is_some).then(|| BarEntry {
                category: (*category).to_owned(),
                cells: row.cells.clone(),
            })
        })
        .collect();
    if let Some(block) = render_chart(setup_context, servers, title, direction, unit, &entries) {
        blocks.push(block);
    }
}

fn render_chart(
    setup_context: &str,
    servers: &[&str],
    title: &str,
    direction: Direction,
    unit: DisplayUnit,
    entries: &[BarEntry],
) -> Option<String> {
    if entries.is_empty() || servers.is_empty() {
        return None;
    }

    let any_marked = entries
        .iter()
        .any(|entry| entry.cells.iter().flatten().any(|cell| cell.is_marked));

    let categories: Vec<String> = entries
        .iter()
        .map(|entry| {
            let marked = entry.cells.iter().flatten().any(|cell| cell.is_marked);
            if marked {
                format!("{} *", entry.category)
            } else {
                entry.category.clone()
            }
        })
        .collect();

    let mut largest_value = 0.0_f64;
    let mut series = Vec::with_capacity(servers.len());
    for (server_index, server_name) in servers.iter().enumerate() {
        let mut data = Vec::with_capacity(entries.len());
        let mut ranges = Vec::with_capacity(entries.len());
        let mut has_range = false;

        for entry in entries {
            let cell = entry.cells.get(server_index).copied().flatten();
            if let Some(cell) = cell {
                let median = round_to(cell.spread.median / unit.divisor, unit.decimals);
                let lowest = round_to(cell.spread.lowest / unit.divisor, unit.decimals);
                let highest = round_to(cell.spread.highest / unit.divisor, unit.decimals);
                if median > largest_value {
                    largest_value = median;
                }
                data.push(json_number(median));
                if (highest - lowest).abs() > f64::EPSILON {
                    has_range = true;
                    ranges.push(json!([json_number(lowest), json_number(highest)]));
                } else {
                    ranges.push(Value::Null);
                }
            } else {
                data.push(Value::Null);
                ranges.push(Value::Null);
            }
        }

        let mut item = Map::new();
        item.insert("name".to_owned(), Value::String((*server_name).to_owned()));
        item.insert("data".to_owned(), Value::Array(data));
        if has_range {
            item.insert("ranges".to_owned(), Value::Array(ranges));
        }
        series.push(Value::Object(item));
    }

    let base_title = if setup_context.is_empty() {
        title.to_owned()
    } else {
        format!("{title}, {setup_context}")
    };
    let title_text = if unit.append_unit_to_title {
        format!("{base_title} ({})", unit.title_unit)
    } else {
        base_title
    };

    let mut subtitle_parts = Vec::new();
    subtitle_parts.push(direction.sentence_case());
    if any_marked {
        subtitle_parts.push("* Load generator was busy too.");
    }
    let subtitle_text = subtitle_parts.join(" ");

    let description = build_description(
        setup_context,
        servers,
        title,
        direction,
        unit,
        entries,
        any_marked,
    );

    let height = match entries.len() {
        1 => 210,
        2 => 260,
        3 => 320,
        count => 120 + count * 64,
    };
    let bar_height = if entries.len() == 1 { "65%" } else { "80%" };

    let mut xaxis = Map::new();
    xaxis.insert("categories".to_owned(), json!(categories));
    xaxis.insert("title".to_owned(), json!({ "text": unit.axis_title }));
    if largest_value > 0.0 {
        xaxis.insert(
            "max".to_owned(),
            json_number(axis_max_with_label_room(largest_value)),
        );
    }

    let mut options = Map::new();
    options.insert("description".to_owned(), Value::String(description));
    options.insert(
        "chart".to_owned(),
        json!({ "type": "bar", "height": height }),
    );
    options.insert(
        "plotOptions".to_owned(),
        json!({ "bar": { "horizontal": true, "barHeight": bar_height } }),
    );
    options.insert("title".to_owned(), json!({ "text": title_text }));
    options.insert("subtitle".to_owned(), json!({ "text": subtitle_text }));
    options.insert("series".to_owned(), Value::Array(series));
    options.insert("xaxis".to_owned(), Value::Object(xaxis));

    let body = serde_json::to_string_pretty(&Value::Object(options)).unwrap();
    Some(format!("```chart\n{body}\n```"))
}

fn build_description(
    setup_context: &str,
    servers: &[&str],
    title: &str,
    direction: Direction,
    unit: DisplayUnit,
    entries: &[BarEntry],
    any_marked: bool,
) -> String {
    let mut out = String::new();
    let kind = if servers.len() > 1 {
        "Grouped bar chart"
    } else {
        "Bar chart"
    };
    let title_phrase = title_as_phrase(title);
    let subject = match (setup_context.is_empty(), unit.append_unit_to_title) {
        (true, true) => format!("{title_phrase} in {}", unit.axis_title),
        (true, false) => title_phrase,
        (false, true) => format!("{title_phrase} ({setup_context}) in {}", unit.axis_title),
        (false, false) => format!("{title_phrase} ({setup_context})"),
    };
    write!(out, "{kind} of {subject}, {}.", direction.phrase()).unwrap();

    if servers.len() >= 2 {
        let summaries: Vec<String> = entries
            .iter()
            .map(|entry| {
                let leader = clear_leader(servers, &entry.cells, direction);
                let text = match leader {
                    Some((name, spread)) => format!(
                        "{name} ({} {})",
                        format_display(spread.median / unit.divisor, unit.decimals),
                        unit.title_unit
                    ),
                    None => "ranges overlap".to_owned(),
                };
                format!("{}: {text}", entry.category)
            })
            .collect();
        write!(
            out,
            " {}: {}.",
            direction.leader_word(),
            summaries.join(", ")
        )
        .unwrap();
    }

    if any_marked {
        out.push_str(" * marks scenarios where the load generator was busy too.");
    }
    out.push_str(" The table below lists every value.");
    out
}

/// Names the better server only when its entire min–max range is strictly separated from every other server's range.
fn clear_leader<'a>(
    servers: &[&'a str],
    cells: &[Option<ChartCell>],
    direction: Direction,
) -> Option<(&'a str, Spread)> {
    let measured: Vec<(&str, Spread)> = servers
        .iter()
        .zip(cells)
        .filter_map(|(name, cell)| Some((*name, (*cell)?.spread)))
        .collect();
    if measured.len() < 2 {
        return None;
    }
    let best = measured
        .iter()
        .copied()
        .min_by(|(_, a), (_, b)| match direction {
            Direction::Higher => b.median.total_cmp(&a.median),
            Direction::Lower => a.median.total_cmp(&b.median),
        })?;
    let is_separated = measured
        .iter()
        .filter(|(name, _)| *name != best.0)
        .all(|(_, other)| match direction {
            Direction::Higher => best.1.lowest > other.highest,
            Direction::Lower => best.1.highest < other.lowest,
        });
    is_separated.then_some(best)
}

/// A round axis end about 30% past the largest bar, so value labels fit beside bars at 320 px.
fn axis_max_with_label_room(largest_value: f64) -> f64 {
    let target = largest_value * 1.3;
    let step = 10_f64.powf(target.log10().floor()) / 2.0;
    let rounded = (target / step).ceil() * step;
    round_to(rounded, 4)
}

fn json_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= (i64::MAX as f64) {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

fn round_to(value: f64, decimals: usize) -> f64 {
    let factor = 10_f64.powi(decimals as i32);
    let rounded = (value * factor).round() / factor;
    if rounded == 0.0 { 0.0 } else { rounded }
}

fn title_as_phrase(title: &str) -> String {
    if title.starts_with("CPU") {
        return title.to_owned();
    }
    let mut chars = title.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_lowercase(), chars.as_str()),
        None => String::new(),
    }
}

fn format_display(value: f64, decimals: usize) -> String {
    let rounded = round_to(value, decimals);
    if decimals == 0 {
        return with_separators(rounded, 0);
    }
    let formatted = with_separators(rounded, decimals);
    if formatted.contains('.') {
        formatted
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    } else {
        formatted
    }
}
