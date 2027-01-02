//! The results of several runs as Markdown.

use std::fmt::Write;

use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Spread {
    pub median: f64,
    lowest: f64,
    highest: f64,
}

/// How numbers are written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unit {
    Count,
    Microseconds,
    Bytes,
    Percent,
}

pub struct Metric {
    pub label: &'static str,
    pub unit: Unit,
    pub read: fn(&Value) -> Option<f64>,
}

/// The runs of one server.
pub struct Column<'a> {
    pub name: &'a str,
    pub runs: Vec<&'a Value>,
    /// Puts an asterisk behind its values.
    pub is_marked: bool,
}

impl Spread {
    pub fn of(values: impl Iterator<Item = f64>) -> Option<Self> {
        let mut values: Vec<_> = values.collect();
        values.sort_unstable_by(f64::total_cmp);
        let middle = values.len() / 2;
        let median = match values.len() % 2 {
            1 => values[middle],
            _ => values.get(middle.checked_sub(1)?)?.midpoint(values[middle]),
        };
        Some(Self {
            median,
            lowest: *values.first()?,
            highest: *values.last()?,
        })
    }

    /// The median, and the ends in brackets unless they look the same.
    fn describe(self, unit: Unit) -> String {
        let scale = unit.scale(self.median);
        let [median, lowest, highest] = [self.median, self.lowest, self.highest]
            .map(|value| with_separators(value / scale.divisor, scale.decimals));
        let name = scale.name;
        if lowest == highest {
            format!("{median}{name}")
        } else {
            format!("{median}{name} ({lowest}–{highest})")
        }
    }
}

impl Column<'_> {
    pub fn spread(&self, metric: &Metric) -> Option<Spread> {
        Spread::of(self.runs.iter().filter_map(|run| (metric.read)(run)))
    }
}

/// A row for each metric that at least one server has.
pub fn table(columns: &[Column], metrics: &[Metric]) -> String {
    let mut table = String::from("| |");
    for column in columns {
        write!(table, " {} |", column.name).unwrap();
    }
    writeln!(table, "\n| --- {}|", "| --- ".repeat(columns.len())).unwrap();
    for metric in metrics {
        let spreads: Vec<_> = columns.iter().map(|column| column.spread(metric)).collect();
        if spreads.iter().all(Option::is_none) {
            continue;
        }
        write!(table, "| {} |", metric.label).unwrap();
        for (spread, column) in spreads.into_iter().zip(columns) {
            let cell = spread.map_or("-".to_owned(), |spread| {
                let mark = if column.is_marked { " \\*" } else { "" };
                spread.describe(metric.unit) + mark
            });
            write!(table, " {cell} |").unwrap();
        }
        table.push('\n');
    }
    table
}

struct Scale {
    divisor: f64,
    decimals: usize,
    /// With a space before it, except for `%`.
    name: &'static str,
}

impl Unit {
    pub fn describe(self, value: f64) -> String {
        let scale = self.scale(value);
        with_separators(value / scale.divisor, scale.decimals) + scale.name
    }

    fn scale(self, value: f64) -> Scale {
        let (divisor, decimals, name) = match self {
            Self::Count => (1.0, 0, ""),
            Self::Microseconds if value >= 1e6 => (1e6, 2, " s"),
            Self::Microseconds if value >= 1e3 => (1e3, 1, " ms"),
            Self::Microseconds => (1.0, 1, " µs"),
            Self::Bytes => (1e6, 0, " MB"),
            Self::Percent => (0.01, 0, "%"),
        };
        Scale {
            divisor,
            decimals,
            name,
        }
    }
}

/// With commas between thousands.
pub fn with_separators(value: f64, decimals: usize) -> String {
    let digits = format!("{value:.decimals$}");
    let (whole, rest) = digits.split_at(digits.find('.').unwrap_or(digits.len()));
    let mut text = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text + rest
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_the_median_and_the_ends() {
        let spread = |values: &[f64]| Spread::of(values.iter().copied());
        assert_eq!(spread(&[]), None);
        let expected = Spread {
            median: 3.0,
            lowest: 1.0,
            highest: 9.0,
        };
        assert_eq!(spread(&[9.0, 1.0, 3.0]), Some(expected));
        assert_eq!(spread(&[9.0, 1.0, 2.0, 4.0]), Some(expected));
    }

    #[test]
    fn writes_a_row_for_each_known_metric() {
        let metrics = [
            Metric {
                label: "Rate",
                unit: Unit::Count,
                read: |run| run["rate"].as_f64(),
            },
            Metric {
                label: "Latency",
                unit: Unit::Microseconds,
                read: |run| run["latency"].as_f64(),
            },
            Metric {
                label: "Nobody has it",
                unit: Unit::Bytes,
                read: |run| run["memory"].as_f64(),
            },
        ];
        let first = [json!({ "rate": 41_000 }), json!({ "rate": 1000 })];
        let second = json!({ "rate": 950, "latency": 1500 });
        let columns = [
            Column {
                name: "A",
                runs: first.iter().collect(),
                is_marked: true,
            },
            Column {
                name: "B",
                runs: vec![&second],
                is_marked: false,
            },
        ];
        let expected = "| | A | B |\n\
                        | --- | --- | --- |\n\
                        | Rate | 21,000 (1,000–41,000) \\* | 950 |\n\
                        | Latency | - | 1.5 ms |\n";
        assert_eq!(table(&columns, &metrics), expected);
    }
}
