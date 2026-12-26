//! The search for the highest rate that a server sustains.

use serde_json::Value;

use crate::scenarios::{busiest_thread, latency};

/// Two rates that are this close are one result.
const PRECISION: f64 = 1.05;

const MOST_PROBES: usize = 32;

/// The latency up to which a rate counts as sustained.
pub const P99_LIMIT_MS: u64 = 100;

/// Above this, a thread of the generator may have been what was too slow.
const BUSY_THREAD: f64 = 0.85;

/// Where a search begins, and the factor to the next rate. The factor grows up to 2.
#[derive(Clone, Copy, Debug)]
pub struct Start {
    rate: u64,
    step: f64,
}

impl Start {
    /// Nothing is known yet.
    pub fn at(rate: u64) -> Self {
        Self { rate, step: 2.0 }
    }

    /// An earlier search has found this rate, so the result is probably close.
    pub fn near(rate: u64) -> Self {
        Self { rate, step: 1.1 }
    }
}

/// Raises or lowers the rate until it is between one that is sustained and one that is not, and
/// then narrows that down. Returns `None` if no rate is sustained.
///
/// The machine may pause the servers for a moment, so one failure proves little. The lowest rate
/// that was too high therefore gets a second try at the end. If it is sustained then, the search
/// goes on above it. Other failures need no second try, because the result does not depend on them.
pub fn highest_rate(
    start: Start,
    mut is_sustained: impl FnMut(u64) -> anyhow::Result<bool>,
) -> anyhow::Result<Option<u64>> {
    let Start { mut rate, mut step } = start;
    let mut sustained = None;
    // From the highest to the lowest.
    let mut too_high = Vec::new();
    for _ in 0..MOST_PROBES {
        let is_second_try = too_high.last() == Some(&rate);
        if is_sustained(rate)? {
            sustained = Some(rate);
            if is_second_try {
                too_high.pop();
            }
        } else if is_second_try {
            return Ok(sustained);
        } else {
            too_high.push(rate);
        }
        rate = match (sustained, too_high.last()) {
            (Some(low), Some(&high)) => {
                let middle = (low as f64 * high as f64).sqrt() as u64;
                let is_narrow = high as f64 / low as f64 <= PRECISION || middle == low;
                if is_narrow { high } else { middle }
            }
            (Some(low), None) => ((low as f64 * step) as u64).max(low + 1),
            (None, Some(&high)) => ((high as f64 / step) as u64).max(1),
            (None, None) => unreachable!("each try adds a rate to one of them"),
        };
        if sustained.is_none() || too_high.is_empty() {
            step = (step * step).min(2.0);
        }
    }
    Ok(sustained)
}

/// Whether the generator, instead of the server, may have limited this run or search.
pub fn is_generator_the_limit(result: &Value) -> bool {
    result["is_generator_the_limit"] == true || is_generator_busy(result)
}

/// Whether the generator may be the reason why no higher rate was found: it was busy at the highest
/// sustained rate, or at the lowest that was too high.
pub fn is_generator_busy_near(probes: &[Value], highest: Option<u64>) -> bool {
    let rate = |probe: &Value| probe["rate"].as_u64();
    let too_high = probes.iter().filter_map(rate);
    let too_high = too_high.filter(|rate| Some(*rate) > highest).min();
    probes
        .iter()
        .filter(|probe| rate(probe) == highest || rate(probe) == too_high)
        .any(|probe| is_generator_busy(&probe["run"]))
}

/// Why the server has not sustained the rate of this run, if it has not.
pub fn shortfall(run: &Value) -> Option<String> {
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
    (p99 > P99_LIMIT_MS as f64).then(|| format!("p99 {p99:.0} ms"))
}

fn is_generator_busy(run: &Value) -> bool {
    busiest_thread(run).is_some_and(|share| share > BUSY_THREAD)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_the_highest_rate_from_any_start() {
        for limit in [1, 7, 950, 12_345, 1_000_000] {
            for start in [
                Start::at(1),
                Start::at(1000),
                Start::at(50_000),
                Start::near(900),
            ] {
                let mut probes = 0;
                let rate = highest_rate(start, |rate| {
                    probes += 1;
                    Ok(rate <= limit)
                });
                let rate = rate.unwrap().unwrap();
                assert!(rate <= limit && limit as f64 <= rate as f64 * 1.06 + 1.0);
                assert!(probes < MOST_PROBES, "{start:?}, {limit}");
            }
        }
        assert_eq!(highest_rate(Start::at(1000), |_| Ok(false)).unwrap(), None);
    }

    #[test]
    fn a_search_that_begins_near_the_result_is_short() {
        for limit in [950, 1000, 1080] {
            let mut probes = 0;
            let rate = highest_rate(Start::near(1000), |rate| {
                probes += 1;
                Ok(rate <= limit)
            });
            assert!(rate.unwrap().unwrap() <= limit);
            assert!(probes <= 5, "{limit}: {probes}");
        }
    }

    #[test]
    fn a_pause_of_the_machine_does_not_lower_the_result() {
        // Each of these fails once, although the server sustains it.
        for paused in [
            vec![1000],
            vec![4000],
            vec![8000, 5656],
            vec![1000, 500, 250],
        ] {
            let mut paused_later = paused.clone();
            let rate = highest_rate(Start::at(1000), |rate| {
                let place = paused_later.iter().position(|&other| other == rate);
                let is_paused = place.map(|place| paused_later.remove(place)).is_some();
                Ok(rate <= 9000 && !is_paused)
            });
            let rate = rate.unwrap().unwrap();
            assert!((8500..=9000).contains(&rate), "{paused:?}: {rate}");
        }
    }

    #[test]
    fn the_generator_is_the_limit_only_next_to_the_highest_rate() {
        let probe = |rate: u64, share: f64| {
            let run = json!({ "generator": { "thread_busy_shares": [0.1, share] } });
            json!({ "rate": rate, "run": run })
        };
        let quiet = [probe(100, 0.5), probe(200, 0.6), probe(400, 0.99)];
        assert!(!is_generator_busy_near(&quiet, Some(100)));
        assert!(is_generator_busy_near(&quiet, Some(200)));
        assert!(is_generator_busy_near(&quiet, Some(400)));
        assert!(!is_generator_busy_near(&quiet, None));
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
        assert_eq!(shortfall(&run(995, 0, 100, 90_000)), None);
        let reasons = [
            (run(995, 3, 100, 90_000), "3 lost"),
            (run(995, 0, 99, 90_000), "not all messages could be sent"),
            (run(900, 0, 100, 90_000), "90% delivered in time"),
            (run(995, 0, 100, 110_000), "p99 110 ms"),
        ];
        for (run, reason) in reasons {
            assert_eq!(shortfall(&run).as_deref(), Some(reason));
        }
    }
}
