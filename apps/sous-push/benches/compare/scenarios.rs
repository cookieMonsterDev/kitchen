//! What is measured.

use serde_json::{Value, json};

/// Recipients of a message. FCM takes no more tokens from Gorush in one request.
const MANY: u64 = 500;

/// The aim of sous-push for deliveries in a second.
pub const TARGET_RATE: u64 = 10_000;

/// Of the generator. Each has one request at a time. The servers answer a request after some
/// milliseconds, so with 64 connections it could not send 10,000 in a second.
const CONNECTIONS: u64 = 512;

/// With more, Gorush needs more CPU time and memory for a message. sous-push needs less.
const GORUSH_CONNECTIONS: u64 = 64;

/// Apple allows this many concurrent requests on a connection.
const APNS_STREAMS: u64 = 1000;

/// And the others allow this many.
const OTHER_STREAMS: u64 = 100;

/// Of the simulated providers for each answer, in milliseconds.
const DELAY_MS: (u64, u64) = (20, 80);

/// How long the provider asks to wait in [`Faults::Usual`].
const THROTTLED_SECONDS: u64 = 3;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Provider {
    Apns,
    Fcm,
    WebPush,
}

impl Provider {
    /// As the generator wants it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Apns => "apns",
            Self::Fcm => "fcm",
            Self::WebPush => "web-push",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Load {
    /// Deliveries in a second.
    Rate(u64),
    /// As fast as the server takes them, with at most so many on their way.
    Full { window: u64 },
    /// The highest rate that the server sustains.
    Highest,
}

/// What goes wrong in a run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Faults {
    None,
    /// Some devices are gone, some requests fail, and in the middle the provider asks to wait.
    Usual,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Scenario {
    pub name: &'static str,
    pub description: &'static str,
    pub provider: Provider,
    pub connections: u64,
    /// In a request.
    pub messages: u64,
    /// Of a message.
    pub recipients: u64,
    pub load: Load,
    /// Deliveries of the measured part, and before it.
    pub total: u64,
    pub warm_up: u64,
    pub has_keys: bool,
    pub urgent_rate: u64,
    pub faults: Faults,
    /// Whether Gorush can do the same.
    pub is_for_gorush: bool,
}

impl Scenario {
    pub fn all(is_quick: bool) -> Vec<Self> {
        let target = Self {
            name: "single",
            description: "One message in a request, 10,000 each second",
            provider: Provider::Apns,
            connections: CONNECTIONS,
            messages: 1,
            recipients: 1,
            load: Load::Rate(TARGET_RATE),
            total: 60 * TARGET_RATE,
            warm_up: 5 * TARGET_RATE,
            has_keys: false,
            urgent_rate: 0,
            faults: Faults::None,
            is_for_gorush: false,
        };
        // Each probe of a search is one run.
        let limit = Self {
            load: Load::Highest,
            total: 15 * TARGET_RATE,
            ..target.clone()
        };
        let gorush = Self {
            load: Load::Full { window: 16_000 },
            total: 1_000_000,
            warm_up: 100_000,
            is_for_gorush: true,
            ..target.clone()
        };
        let all = vec![
            Self {
                name: "single-keys",
                description: "The same with an `Idempotency-Key` in each request",
                has_keys: true,
                ..target.clone()
            },
            Self {
                name: "single-fcm",
                description: "The same with FCM",
                provider: Provider::Fcm,
                ..target.clone()
            },
            Self {
                name: "many",
                description: "One message to 500 users in a request, 10,000 deliveries each second",
                recipients: MANY,
                ..target.clone()
            },
            Self {
                name: "many-fcm",
                description: "The same with FCM",
                provider: Provider::Fcm,
                recipients: MANY,
                ..target.clone()
            },
            Self {
                name: "batch",
                description: "100 messages in a request, 10,000 each second",
                messages: 100,
                ..target.clone()
            },
            Self {
                name: "batch-fcm",
                description: "The same with FCM",
                provider: Provider::Fcm,
                messages: 100,
                ..target.clone()
            },
            Self {
                name: "web-push",
                description: "One message to 500 browsers, encrypted for each, 10,000 each second",
                provider: Provider::WebPush,
                recipients: MANY,
                ..target.clone()
            },
            Self {
                name: "urgent",
                description: "As many normal messages as possible, and 20 urgent ones each second",
                recipients: MANY,
                load: Load::Full { window: 100_000 },
                total: 4_000_000,
                urgent_rate: 20,
                ..target.clone()
            },
            Self {
                name: "errors",
                description: "2% of the devices are gone, 1% of the requests fail with 503, and in \
                              the middle the provider answers 429 with `Retry-After`",
                provider: Provider::Fcm,
                faults: Faults::Usual,
                ..target.clone()
            },
            Self {
                name: "single-limit",
                description: "The highest rate with one message in a request",
                ..limit.clone()
            },
            Self {
                name: "many-limit",
                description: "The highest rate with one message to 500 users in a request",
                recipients: MANY,
                ..limit.clone()
            },
            Self {
                name: "batch-limit",
                description: "The highest rate with 100 messages in a request",
                messages: 100,
                ..limit
            },
            Self {
                name: "gorush-apns-many",
                description: "APNs, 500 devices in a request, as fast as possible",
                recipients: MANY,
                ..gorush.clone()
            },
            Self {
                name: "gorush-fcm-many",
                description: "FCM, 500 devices in a request, as fast as possible",
                provider: Provider::Fcm,
                recipients: MANY,
                ..gorush.clone()
            },
            Self {
                name: "gorush-apns-single",
                description: "APNs, one device in a request, as fast as possible",
                total: 300_000,
                warm_up: 30_000,
                ..gorush.clone()
            },
            Self {
                name: "gorush-fcm-single",
                description: "FCM, one device in a request, as fast as possible",
                provider: Provider::Fcm,
                total: 300_000,
                warm_up: 30_000,
                ..gorush.clone()
            },
            Self {
                name: "gorush-apns-single-64",
                description: "The same with APNs from 64 connections, with which Gorush does best",
                connections: GORUSH_CONNECTIONS,
                total: 300_000,
                warm_up: 30_000,
                ..gorush.clone()
            },
            Self {
                name: "gorush-fcm-single-64",
                description: "The same with FCM from 64 connections, with which Gorush does best",
                provider: Provider::Fcm,
                connections: GORUSH_CONNECTIONS,
                total: 300_000,
                warm_up: 30_000,
                ..gorush
            },
        ];
        let mut all = [vec![target], all].concat();
        if is_quick {
            // Searching takes many runs.
            all.retain(|scenario| scenario.load != Load::Highest);
            for scenario in &mut all {
                scenario.total /= 20;
                scenario.warm_up /= 10;
            }
        }
        all
    }

    /// The same with one of so many parts of the measured deliveries, in whole requests.
    pub fn shortened(self, parts: u64) -> Self {
        let of_request = self.messages * self.recipients;
        Self {
            total: (self.total / parts / of_request).max(1) * of_request,
            ..self
        }
    }

    /// The same with a fixed rate.
    pub fn at_rate(&self, rate: u64) -> Self {
        Self {
            load: Load::Rate(rate),
            total: self.total / TARGET_RATE * rate,
            ..self.clone()
        }
    }

    /// The arguments of the generator that do not depend on the server.
    pub fn arguments(&self) -> Vec<String> {
        let mut arguments = vec![
            ("--provider", self.provider.name().to_owned()),
            ("--connections", self.connections.to_string()),
            ("--messages", self.messages.to_string()),
            ("--recipients", self.recipients.to_string()),
            ("--total", self.total.to_string()),
            ("--warm-up", self.warm_up.to_string()),
            ("--behaviour", self.behaviour().to_string()),
        ];
        match self.load {
            Load::Rate(rate) => arguments.push(("--rate", rate.to_string())),
            Load::Full { window } => arguments.push(("--window", window.to_string())),
            Load::Highest => {}
        }
        if self.urgent_rate > 0 {
            arguments.push(("--urgent-rate", self.urgent_rate.to_string()));
        }
        for (seconds, behaviour) in self.later_behaviours() {
            arguments.push(("--later", format!("{seconds}={behaviour}")));
        }
        let mut arguments: Vec<_> = arguments
            .into_iter()
            .flat_map(|(name, value)| [name.to_owned(), value])
            .collect();
        if self.has_keys {
            arguments.push("--keys".to_owned());
        }
        arguments
    }

    /// Of the simulated providers. They have no quotas, because these would hide what the servers can
    /// do.
    fn behaviour(&self) -> Value {
        let streams = match self.provider {
            Provider::Apns => APNS_STREAMS,
            Provider::Fcm | Provider::WebPush => OTHER_STREAMS,
        };
        let (start, end) = DELAY_MS;
        json!({
            "delay_ms": { "start": start, "end": end },
            "streams": streams,
            "first_streams": streams,
            "limits": { "project_per_minute": null, "device_per_minute": null },
        })
    }

    /// Seconds after the start of the measured part, and the behaviour from then on.
    fn later_behaviours(&self) -> Vec<(u64, Value)> {
        let Load::Rate(rate) = self.load else {
            return Vec::new();
        };
        if self.faults == Faults::None {
            return Vec::new();
        }
        let refusal = |status: u16, name: &str, code: &str, headers: Vec<[&str; 2]>| {
            let details = json!([{
                "@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError",
                "errorCode": code,
            }]);
            let error = json!({
                "code": status, "message": "Simulated.", "status": name, "details": details,
            });
            let body = json!({ "error": error }).to_string();
            json!({ "answer": { "status": status, "headers": headers, "body": body } })
        };
        let json = ["content-type", "application/json"];
        let unavailable = json!({
            "service": "fcm",
            "matching": { "share_of_requests": 0.01 },
            "ending": refusal(503, "UNAVAILABLE", "UNAVAILABLE", vec![json]),
        });
        let throttled = json!({
            "service": "fcm",
            "matching": "any",
            "ending": refusal(
                429, "RESOURCE_EXHAUSTED", "QUOTA_EXCEEDED", vec![json, ["retry-after", "2"]],
            ),
        });
        let with = |rules: Vec<Value>| {
            let mut behaviour = self.behaviour();
            behaviour["gone_share"] = json!(0.02);
            behaviour["rules"] = json!(rules);
            behaviour
        };
        // It ends after a time and not after a number of answers, because sous-push sends only one
        // request until it knows that the provider works again.
        let middle = self.total / rate / 2;
        vec![
            (0, with(vec![unavailable.clone()])),
            (middle, with(vec![throttled])),
            (middle + THROTTLED_SECONDS, with(vec![unavailable])),
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn each_scenario_has_a_name_of_its_own() {
        let all = Scenario::all(false);
        let names: BTreeSet<_> = all.iter().map(|scenario| scenario.name).collect();
        assert_eq!(names.len(), all.len());
    }

    #[test]
    fn requests_divide_the_deliveries_evenly() {
        for scenario in [Scenario::all(false), Scenario::all(true)].concat() {
            let deliveries = scenario.messages * scenario.recipients;
            assert_eq!(scenario.total % deliveries, 0, "{}", scenario.name);
            assert_eq!(scenario.warm_up % deliveries, 0, "{}", scenario.name);
        }
    }

    #[test]
    fn the_provider_asks_to_wait_in_the_middle() {
        let all = Scenario::all(false);
        let errors = all.iter().find(|one| one.name == "errors").unwrap();
        let behaviours = errors.later_behaviours();
        assert_eq!(behaviours[0].0, 0);
        assert_eq!(behaviours[1].0, 30);
        let first = &behaviours[1].1["rules"][0]["ending"]["answer"];
        assert_eq!(first["status"], 429);
        assert_eq!(behaviours[2].0, 33);
        assert_eq!(behaviours[2].1, behaviours[0].1);
        let others = all.iter().filter(|one| one.name != "errors");
        assert!(
            others
                .into_iter()
                .all(|one| one.later_behaviours().is_empty())
        );
    }

    #[test]
    fn a_shorter_run_has_whole_requests() {
        for scenario in Scenario::all(false) {
            let deliveries = scenario.messages * scenario.recipients;
            let (total, name) = (scenario.total, scenario.name);
            let shorter = scenario.clone().shortened(3);
            assert_eq!(shorter.total % deliveries, 0, "{name}");
            assert!((total / 3 - deliveries..=total / 3).contains(&shorter.total));
            assert_eq!(scenario.clone().shortened(1), scenario);
        }
    }

    #[test]
    fn a_probe_takes_as_long_at_each_rate() {
        let all = Scenario::all(false);
        let limit = all.iter().find(|one| one.load == Load::Highest).unwrap();
        let probe = limit.at_rate(40_000);
        assert_eq!((probe.load, probe.total), (Load::Rate(40_000), 600_000));
    }
}
