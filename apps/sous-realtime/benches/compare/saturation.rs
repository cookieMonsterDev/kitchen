//! The search for the highest rate that a server sustains.

use serde_json::Value;

use crate::scenarios::{busiest_thread, latency};

/// Two rates that are this close are one result.
const PRECISION: f64 = 1.05;

const MOST_PROBES: usize = 24;

/// Above this, a thread of the generator may have been what was too slow.
pub const BUSY_THREAD: f64 = 0.85;

/// Doubles or halves the rate until it is between one that is sustained and one that is not,
/// and then narrows that down. Returns `None` if no rate is sustained.
pub fn highest_rate(
    start: u64,
    mut is_sustained: impl FnMut(u64) -> anyhow::Result<bool>,
) -> anyhow::Result<Option<u64>> {
    let (mut sustained, mut too_high) = (None, None);
    let mut rate = start.max(1);
    for _ in 0..MOST_PROBES {
        if is_sustained(rate)? {
            sustained = Some(rate);
        } else {
            too_high = Some(rate);
        }
        rate = match (sustained, too_high) {
            (Some(low), None) => low * 2,
            (None, Some(high)) if high > 1 => high / 2,
            (Some(low), Some(high)) if high as f64 / low as f64 > PRECISION => {
                let middle = (low as f64 * high as f64).sqrt() as u64;
                if middle == low {
                    return Ok(sustained);
                }
                middle
            }
            _ => return Ok(sustained),
        };
    }
    Ok(sustained)
}

/// Whether the generator may be the reason why no higher rate was found: it was busy at the highest
/// sustained rate, or at the lowest that was too high.
pub fn is_generator_the_limit(probes: &[Value], highest: Option<u64>) -> bool {
    let rate = |probe: &Value| probe["rate"].as_u64();
    let too_high = probes.iter().filter_map(rate);
    let too_high = too_high.filter(|rate| Some(*rate) > highest).min();
    probes
        .iter()
        .filter(|probe| rate(probe) == highest || rate(probe) == too_high)
        .any(|probe| is_generator_busy(&probe["run"]))
}

/// Why the server has not sustained the rate of this run, if it has not.
pub fn shortfall(run: &Value, p99_limit_ms: u64) -> Option<String> {
    let deliveries = &run["deliveries"];
    let number = |value: &Value| value.as_f64().unwrap_or_default();
    let (offered, achieved) = (
        number(&deliveries["offered_per_second"]),
        number(&deliveries["achieved_per_second"]),
    );
    if number(&deliveries["lost"]) > 0.0 {
        return Some(format!("{} lost", deliveries["lost"]));
    }
    if number(&run["messages"]["sent"]) < number(&run["messages"]["scheduled"]) {
        return Some("not all messages could be sent".to_owned());
    }
    if achieved < 0.99 * offered {
        return Some(format!(
            "{:.0}% delivered in time",
            100.0 * achieved / offered
        ));
    }
    let p99 = latency(run, "delivery", "p99").unwrap_or(f64::INFINITY) / 1000.0;
    (p99 > p99_limit_ms as f64).then(|| format!("p99 {p99:.0} ms"))
}

pub fn is_generator_busy(run: &Value) -> bool {
    busiest_thread(run).is_some_and(|share| share > BUSY_THREAD)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_the_highest_rate_from_any_start() {
        for limit in [1, 7, 950, 12_345, 1_000_000] {
            for start in [1, 1000, 50_000] {
                let mut probes = 0;
                let rate = highest_rate(start, |rate| {
                    probes += 1;
                    Ok(rate <= limit)
                });
                let rate = rate.unwrap().unwrap();
                assert!(rate <= limit && limit as f64 <= rate as f64 * 1.06 + 1.0);
                assert!(probes <= MOST_PROBES);
            }
        }
        assert_eq!(highest_rate(1000, |_| Ok(false)).unwrap(), None);
    }

    #[test]
    fn the_generator_is_the_limit_only_next_to_the_highest_rate() {
        let probe = |rate: u64, share: f64| {
            let run = json!({ "generator": { "thread_busy_shares": [0.1, share] } });
            json!({ "rate": rate, "run": run })
        };
        let quiet = [probe(100, 0.5), probe(200, 0.6), probe(400, 0.99)];
        assert!(!is_generator_the_limit(&quiet, Some(100)));
        assert!(is_generator_the_limit(&quiet, Some(200)));
        assert!(is_generator_the_limit(&quiet, Some(400)));
        assert!(!is_generator_the_limit(&quiet, None));
    }

    #[test]
    fn says_why_a_rate_is_not_sustained() {
        let run = |achieved, lost, sent, p99| {
            json!({
                "deliveries": {
                    "offered_per_second": 1000, "achieved_per_second": achieved, "lost": lost,
                },
                "messages": { "scheduled": 100, "sent": sent },
                "latency_microseconds": { "delivery": { "p99": p99 } },
            })
        };
        assert_eq!(shortfall(&run(995, 0, 100, 90_000), 100), None);
        let reasons = [
            (run(995, 3, 100, 90_000), "3 lost"),
            (run(995, 0, 99, 90_000), "not all messages could be sent"),
            (run(900, 0, 100, 90_000), "90% delivered in time"),
            (run(995, 0, 100, 110_000), "p99 110 ms"),
        ];
        for (run, reason) in reasons {
            assert_eq!(shortfall(&run, 100).as_deref(), Some(reason));
        }
    }
}
