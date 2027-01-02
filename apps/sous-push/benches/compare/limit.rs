//! The search for the highest rate that a server sustains.

use serde_json::{Value, json};

/// Two rates that are this close are one result.
const PRECISION: f64 = 1.05;

const MOST_PROBES: usize = 24;

/// Up to this latency from the request to the provider, a rate counts as sustained.
pub const P99_LIMIT_MS: u64 = 500;

/// Shares of the CPUs of a container.
const BUSY_SIMULATOR: f64 = 0.5;
const BUSY_GENERATOR: f64 = 0.8;

/// Doubles or halves the rate until one is sustained and another is not, and then tries the middle
/// until both are close. A failure can be a pause of the machine, so the lowest rate that was too
/// high gets a second try at the end.
///
/// `probe` runs with a rate. Returns the highest sustained rate, its run, and all rates with what was
/// wrong with them.
pub fn find(
    first_rate: u64,
    mut probe: impl FnMut(u64) -> anyhow::Result<Value>,
) -> anyhow::Result<Value> {
    let mut rate = first_rate;
    let mut best: Option<(u64, Value)> = None;
    let mut too_high: Vec<u64> = Vec::new();
    let mut probes = Vec::new();
    let mut is_limit_elsewhere = false;
    for _ in 0..MOST_PROBES {
        let is_second_try = too_high.last() == Some(&rate);
        let run = probe(rate)?;
        let shortfall = shortfall(&run, rate);
        probes.push(json!({
            "rate": rate,
            "shortfall": shortfall,
            "p99_us": run["latencies"]["main"]["p99_us"],
        }));
        if shortfall.is_none() {
            if is_second_try {
                too_high.pop();
            }
            best = Some((rate, run));
        } else if is_second_try {
            is_limit_elsewhere = is_other_busy(&run);
            break;
        } else {
            too_high.push(rate);
        }
        rate = match (&best, too_high.last()) {
            (Some((low, _)), Some(&high)) => {
                let is_close = high as f64 / *low as f64 <= PRECISION;
                let middle = (*low as f64 * high as f64).sqrt() as u64;
                if is_close || middle <= *low {
                    high
                } else {
                    middle
                }
            }
            (Some((low, _)), None) => low * 2,
            (None, _) => (rate / 2).max(1),
        };
    }
    let (rate, run) = best.unzip();
    Ok(json!({
        "highest_rate": rate,
        "best": run,
        "is_limit_elsewhere": is_limit_elsewhere,
        "probes": probes,
    }))
}

/// Why the server has not sustained the rate, if it has not.
fn shortfall(run: &Value, rate: u64) -> Option<String> {
    let deliveries = &run["deliveries"];
    let count = |name: &str| deliveries[name].as_u64().unwrap_or_default();
    for name in ["lost", "without_answer"] {
        if count(name) > 0 {
            return Some(format!("{} {}", count(name), name.replace('_', " ")));
        }
    }
    if deliveries["refused"]
        .as_object()
        .is_some_and(|refused| !refused.is_empty())
    {
        return Some(format!("refused {}", deliveries["refused"]));
    }
    let achieved = deliveries["per_second"].as_f64().unwrap_or_default();
    if achieved < 0.97 * rate as f64 {
        return Some(format!("only {achieved:.0} in a second"));
    }
    let p99 = run["latencies"]["main"]["p99_us"].as_f64()? / 1000.0;
    (p99 > P99_LIMIT_MS as f64).then(|| format!("p99 {p99:.0} ms"))
}

/// Whether the simulated providers or the generator were busy, so that the server may do better.
pub fn is_other_busy(run: &Value) -> bool {
    let share = |role: &str| {
        let share = &run["usage"][role]["busy_share"];
        share.as_f64().unwrap_or_default()
    };
    run["is_limit_elsewhere"] == true
        || share("simulator") > BUSY_SIMULATOR
        || share("generator") > BUSY_GENERATOR
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(p99_us: u64) -> Value {
        json!({
            "deliveries": { "lost": 0, "without_answer": 0, "refused": {}, "per_second": 1e9 },
            "latencies": { "main": { "p99_us": p99_us } },
        })
    }

    #[test]
    fn finds_the_highest_rate() {
        for limit in [700, 9000, 10_000, 123_456] {
            let mut probes = 0;
            let found = find(10_000, |rate| {
                probes += 1;
                Ok(run(if rate <= limit { 1 } else { 900_000 }))
            });
            let found = found.unwrap();
            let rate = found["highest_rate"].as_u64().unwrap();
            assert!(
                rate <= limit && limit as f64 <= rate as f64 * 1.06,
                "{found}"
            );
            assert_eq!(found["best"], run(1));
            assert!(probes < MOST_PROBES);
        }
        let found = find(4, |_| Ok(run(900_000))).unwrap();
        assert_eq!(found["highest_rate"], Value::Null);
    }

    #[test]
    fn a_pause_of_the_machine_does_not_lower_the_result() {
        let mut has_paused = false;
        let found = find(1000, |rate| {
            let pauses = rate == 2000 && !has_paused;
            has_paused |= pauses;
            Ok(run(if rate <= 2100 && !pauses { 1 } else { 900_000 }))
        });
        let rate = found.unwrap()["highest_rate"].as_u64().unwrap();
        assert!((2000..=2100).contains(&rate), "{rate}");
    }

    #[test]
    fn a_rate_is_only_sustained_without_losses() {
        assert_eq!(shortfall(&run(1), 100), None);
        for (field, value) in [
            ("lost", json!(1)),
            ("without_answer", json!(1)),
            ("refused", json!({ "503": 1 })),
            ("per_second", json!(90.0)),
        ] {
            let mut run = run(1);
            run["deliveries"][field] = value;
            assert!(shortfall(&run, 100).is_some(), "{field}");
        }
    }

    #[test]
    fn notices_a_busy_simulator() {
        let run = |simulator: f64, generator: f64| {
            json!({ "usage": {
                "simulator": { "busy_share": simulator }, "generator": { "busy_share": generator },
            } })
        };
        assert!(!is_other_busy(&run(0.4, 0.7)));
        assert!(is_other_busy(&run(0.6, 0.1)));
        assert!(is_other_busy(&run(0.1, 0.9)));
    }
}
