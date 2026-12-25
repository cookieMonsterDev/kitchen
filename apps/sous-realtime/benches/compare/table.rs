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

    fn describe(self, unit: Unit) -> String {
        let median = unit.format(self.median);
        if self.lowest == self.highest {
            return median;
        }
        let (lowest, highest) = (unit.format(self.lowest), unit.format(self.highest));
        format!("{median} ({lowest}–{highest})")
    }
}

/// A column for each server, and the ratio of the first to the second if there are two.
pub fn table(metrics: &[Metric], servers: &[(&str, Vec<&Value>)]) -> String {
    let mut table = String::from("| |");
    for (name, _) in servers {
        write!(table, " {name} |").unwrap();
    }
    let has_ratio = servers.len() == 2;
    table += if has_ratio { " Ratio |\n" } else { "\n" };
    table += &"| --- ".repeat(1 + servers.len() + usize::from(has_ratio));
    table += "|\n";
    for metric in metrics {
        let spreads: Vec<_> = servers
            .iter()
            .map(|(_, runs)| Spread::of(runs.iter().filter_map(|run| (metric.read)(run))))
            .collect();
        write!(table, "| {} |", metric.label).unwrap();
        for spread in &spreads {
            let cell = spread.map_or("-".to_owned(), |spread| spread.describe(metric.unit));
            write!(table, " {cell} |").unwrap();
        }
        if let [first, second] = spreads[..] {
            let ratio = first.zip(second).map(|(a, b)| a.median / b.median);
            let ratio = ratio.filter(|ratio| ratio.is_finite());
            let ratio = ratio.map_or("-".to_owned(), |ratio| format!("{ratio:.2}"));
            write!(table, " {ratio} |").unwrap();
        }
        table.push('\n');
    }
    table
}

impl Unit {
    fn format(self, value: f64) -> String {
        match self {
            Self::Count => with_separators(value),
            Self::Bytes if value.abs() >= 1024.0 * 1024.0 => {
                format!("{:.1} MiB", value / 1024.0 / 1024.0)
            }
            Self::Bytes => format!("{:.1} KiB", value / 1024.0),
            Self::Microseconds if value >= 1000.0 => format!("{:.2} ms", value / 1000.0),
            Self::Microseconds => format!("{value:.0} µs"),
            Self::Ratio => format!("{value:.2}"),
            Self::Percent => format!("{:.0}%", value * 100.0),
        }
    }
}

fn with_separators(value: f64) -> String {
    let digits = format!("{value:.0}");
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) && !text.ends_with('-') {
            text.push(',');
        }
        text.push(digit);
    }
    text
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
    fn compares_two_servers() {
        const METRICS: &[Metric] = &[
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
        ];
        let first = [json!({"rate": 3_000_000}), json!({"rate": 1000})];
        let second = json!({"rate": 500_250, "latency": 1500});
        let servers = [("a", first.iter().collect()), ("b", vec![&second])];
        assert_eq!(
            table(METRICS, &servers),
            "| | a | b | Ratio |\n\
             | --- | --- | --- | --- |\n\
             | Rate | 1,500,500 (1,000–3,000,000) | 500,250 | 3.00 |\n\
             | Latency | - | 1.50 ms | - |\n"
        );
    }

    #[test]
    fn separates_thousands() {
        for (value, text) in [(0.0, "0"), (999.6, "1,000"), (-123_456.0, "-123,456")] {
            assert_eq!(with_separators(value), text);
        }
    }
}
