//! The results of several runs as a Markdown table.

use std::fmt::Write;

use serde_json::Value;

use crate::scenarios::{Metric, Unit};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spread {
    pub median: f64,
    pub lowest: f64,
    pub highest: f64,
}

impl Spread {
    pub fn of(values: impl Iterator<Item = f64>) -> Option<Self> {
        let mut values: Vec<_> = values.collect();
        values.sort_unstable_by(f64::total_cmp);
        let middle = values.len() / 2;
        let median = if values.len() % 2 == 1 {
            values[middle]
        } else {
            values.get(middle.checked_sub(1)?)?.midpoint(values[middle])
        };
        Some(Self {
            median,
            lowest: *values.first()?,
            highest: *values.last()?,
        })
    }

    /// The median, and the ends in the same unit unless they look the same.
    fn describe(self, unit: Unit) -> String {
        let scale = unit.scale(self.median);
        let [median, lowest, highest] =
            [self.median, self.lowest, self.highest].map(|value| scale.number(value));
        let name = scale.name;
        if lowest == highest {
            format!("{median}{name}")
        } else {
            format!("{median}{name} ({lowest}–{highest})")
        }
    }
}

/// The rows about one scenario.
pub struct Group<'a> {
    /// Stands above the rows if a table has several groups.
    pub heading: Option<String>,
    pub metrics: Vec<Metric>,
    pub columns: Vec<Column<'a>>,
}

/// The runs of one server.
pub struct Column<'a> {
    pub runs: Vec<&'a Value>,
    /// Puts an asterisk behind its values.
    pub is_marked: bool,
}

/// A column for each server, and the ratio of the first to the second if there are two.
pub fn table(servers: &[&str], groups: &[Group]) -> String {
    let has_ratio = servers.len() == 2;
    let columns = servers.len() + usize::from(has_ratio);
    let mut table = String::from("| Metric |");
    for server in servers {
        write!(table, " {server} |").unwrap();
    }
    table += if has_ratio { " Ratio |\n" } else { "\n" };
    table += &"| --- ".repeat(1 + columns);
    table += "|\n";
    for group in groups {
        if let Some(heading) = &group.heading {
            writeln!(table, "| **{heading}** |{}", " |".repeat(columns)).unwrap();
        }
        for metric in &group.metrics {
            let spreads = group.columns.iter().map(|column| {
                let values = column.runs.iter().filter_map(|run| metric.read(run));
                Spread::of(values)
            });
            let spreads: Vec<_> = spreads.collect();
            write!(table, "| {} |", metric.label).unwrap();
            for (spread, column) in spreads.iter().zip(&group.columns) {
                let cell = spread.map_or("-".to_owned(), |spread| spread.describe(metric.unit));
                let mark = if column.is_marked && spread.is_some() {
                    " \\*"
                } else {
                    ""
                };
                write!(table, " {cell}{mark} |").unwrap();
            }
            if let [first, second] = spreads[..] {
                let ratio = first.zip(second).map(|(a, b)| a.median / b.median);
                let ratio = ratio.filter(|ratio| ratio.is_finite());
                let ratio = ratio.map_or("-".to_owned(), describe_ratio);
                write!(table, " {ratio} |").unwrap();
            }
            table.push('\n');
        }
    }
    table
}

/// How the values of a cell are written.
struct Scale {
    unit: f64,
    decimals: usize,
    /// With a space before it, except for `%`.
    name: &'static str,
}

impl Unit {
    fn scale(self, value: f64) -> Scale {
        let scale = |unit, decimals, name| Scale {
            unit,
            decimals,
            name,
        };
        match self {
            Self::Count if value >= 1e7 => scale(1e6, 1, " million"),
            Self::Count if value >= 1e6 => scale(1e6, 2, " million"),
            Self::Count => scale(1.0, 0, ""),
            Self::Bytes if value.abs() >= 1024.0 * 1024.0 => scale(1024.0 * 1024.0, 1, " MiB"),
            Self::Bytes => scale(1024.0, 1, " KiB"),
            Self::Microseconds if value >= 1e6 => scale(1e6, 2, " s"),
            Self::Microseconds if value >= 1e3 => scale(1e3, 2, " ms"),
            Self::Microseconds if value >= 10.0 => scale(1.0, 0, " µs"),
            Self::Microseconds => scale(1.0, 2, " µs"),
            Self::Ratio => scale(1.0, 2, ""),
            Self::Percent => scale(0.01, 0, "%"),
        }
    }
}

impl Scale {
    fn number(&self, value: f64) -> String {
        with_separators(value / self.unit, self.decimals)
    }
}

fn describe_ratio(ratio: f64) -> String {
    let decimals = if ratio >= 10.0 { 1 } else { 2 };
    with_separators(ratio, decimals)
}

/// With commas between thousands.
pub fn with_separators(value: f64, decimals: usize) -> String {
    let digits = format!("{value:.decimals$}");
    let (whole, rest) = digits.split_at(digits.find('.').unwrap_or(digits.len()));
    let mut text = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) && !text.ends_with('-') {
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
    use crate::scenarios::Source;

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
    fn compares_two_servers() {
        let metrics = vec![
            Metric::new("Rate", Unit::Count, Source::Number("/rate")),
            Metric::new("Latency", Unit::Microseconds, Source::Number("/latency")),
        ];
        let first = [json!({"rate": 3_000_000}), json!({"rate": 1000})];
        let second = json!({"rate": 500_250, "latency": 1500});
        let group = Group {
            heading: Some("One channel".to_owned()),
            metrics,
            columns: vec![
                Column {
                    runs: first.iter().collect(),
                    is_marked: true,
                },
                Column {
                    runs: vec![&second],
                    is_marked: false,
                },
            ],
        };
        assert_eq!(
            table(&["a", "b"], &[group]),
            "| Metric | a | b | Ratio |\n\
             | --- | --- | --- | --- |\n\
             | **One channel** | | | |\n\
             | Rate | 1.50 million (0.00–3.00) \\* | 500,250 | 3.00 |\n\
             | Latency | - | 1.50 ms | - |\n"
        );
    }

    #[test]
    fn writes_the_ends_in_the_unit_of_the_median() {
        let describe = |unit, median, lowest, highest| {
            let spread = Spread {
                median,
                lowest,
                highest,
            };
            spread.describe(unit)
        };
        let time = Unit::Microseconds;
        assert_eq!(
            describe(time, 1200.0, 816.0, 13_500.0),
            "1.20 ms (0.82–13.50)"
        );
        assert_eq!(
            describe(time, 900.0, 430.0, 13_360.0),
            "900 µs (430–13,360)"
        );
        assert_eq!(describe(time, 0.32, 0.3, 0.33), "0.32 µs (0.30–0.33)");
        assert_eq!(describe(time, 2.5e6, 2.5e6, 2.5e6), "2.50 s");
        assert_eq!(describe(Unit::Bytes, 5400.0, 5401.0, 5402.0), "5.3 KiB");
        assert_eq!(
            describe(Unit::Count, 27.7e6, 26.8e6, 28.6e6),
            "27.7 million (26.8–28.6)"
        );
        assert_eq!(describe(Unit::Percent, 0.99, 0.98, 0.99), "99% (98–99)");
    }

    #[test]
    fn separates_thousands() {
        for (value, decimals, text) in [
            (0.0, 0, "0"),
            (999.6, 0, "1,000"),
            (-123_456.0, 0, "-123,456"),
            (1234.5, 2, "1,234.50"),
        ] {
            assert_eq!(with_separators(value, decimals), text);
        }
    }
}
