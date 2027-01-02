//! What arrived, for tests that look at each request and for benchmarks that only count.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Mutex, MutexGuard, PoisonError},
};

use hdrhistogram::Histogram;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::behaviour::{Service, hash_of};

/// An hour. Later requests count as this.
const HIGHEST_LATENCY_US: u64 = 3_600_000_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recorded {
    pub service: Service,
    pub connection: u64,
    pub at: Timestamp,
    pub method: String,
    pub authority: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The device token, the Firebase ID or the number of the subscription.
    pub device: String,
    /// The JSON of the body. Web Push: after decryption.
    pub content: Value,
    pub message_id: Option<String>,
    pub outcome: Outcome,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut found = self.headers.iter().filter(|(known, _)| known == name);
        found.next().map(|(_, value)| value.as_str())
    }

    pub fn is_accepted(&self) -> bool {
        self.outcome.is_accepted()
    }

    /// Extracts the `sous_push.sealed` string from any provider's recorded request, if present.
    pub fn sealed_envelope(&self) -> Option<String> {
        match self.service {
            Service::Apns | Service::ApnsSandbox => self.content["sous_push"]["sealed"]
                .as_str()
                .map(str::to_owned),
            Service::Fcm => {
                if let Some(apns) =
                    self.content["message"]["apns"]["payload"]["sous_push"]["sealed"].as_str()
                {
                    return Some(apns.to_owned());
                }
                let raw = self.content["message"]["data"]["sous_push"].as_str()?;
                let sous: Value = serde_json::from_str(raw).ok()?;
                sous["sealed"].as_str().map(str::to_owned)
            }
            Service::Hms => {
                let raw = self.content["message"]["data"].as_str()?;
                let data: Value = serde_json::from_str(raw).ok()?;
                data["sous_push"]["sealed"].as_str().map(str::to_owned)
            }
            Service::Harmonyos => {
                let raw = self.content["payload"]["extraData"].as_str()?;
                let data: Value = serde_json::from_str(raw).ok()?;
                data["sous_push"]["sealed"].as_str().map(str::to_owned)
            }
            Service::UbuntuTouch => self.content["data"]["message"]["sous_push"]["sealed"]
                .as_str()
                .map(str::to_owned),
            Service::Wns => self.content["sous_push"]["sealed"]
                .as_str()
                .map(str::to_owned),
            Service::WebPush => self.content["notification"]["data"]["sous_push"]["sealed"]
                .as_str()
                .map(str::to_owned),
            _ => None,
        }
    }

    /// Extracts and decrypts `sous_push.sealed` with `subscription`'s RFC 8291 private key and auth
    /// secret, parsing the decrypted plaintext JSON.
    pub fn decrypt_envelope(
        &self,
        subscription: super::subscription::Subscription,
    ) -> Option<Value> {
        let sealed = self.sealed_envelope()?;
        let plain = subscription.unseal(&sealed)?;
        serde_json::from_slice(&plain).ok()
    }

    /// Returns true if `needle` appears anywhere in the raw wire body or headers of this request.
    pub fn contains_raw_bytes(&self, needle: &[u8]) -> bool {
        if needle.is_empty() {
            return false;
        }
        if self.body.windows(needle.len()).any(|win| win == needle) {
            return true;
        }
        self.headers.iter().any(|(name, value)| {
            name.as_bytes().windows(needle.len()).any(|w| w == needle)
                || value.as_bytes().windows(needle.len()).any(|w| w == needle)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Answered(u16),
    /// The sender was told that nothing happened with the request.
    NotProcessed,
    /// The request arrived, but the sender cannot know it.
    NoAnswer,
}

impl Outcome {
    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Answered(200..=299))
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Counts {
    pub requests: u64,
    pub not_processed: u64,
    pub no_answer: u64,
    pub answers: BTreeMap<u16, u64>,
    /// Pushes that were accepted, and how many different ones: a message for a device.
    pub accepted: u64,
    pub different: u64,
    pub connections: u64,
    pub notes: Vec<Note>,
    /// From the time that a message names until its request arrived, for each group of messages.
    pub latencies: BTreeMap<String, Latency>,
    /// Unix time in microseconds.
    pub first_at: Option<i64>,
    pub last_at: Option<i64>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Note {
    pub service: Service,
    pub text: String,
    pub count: u64,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Latency {
    pub count: u64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p99_us: u64,
    pub p999_us: u64,
    pub highest_us: u64,
}

/// How many complete requests to keep.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keep {
    All,
    First(usize),
}

pub struct Records {
    keep: Keep,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    counts: Counts,
    kept: Vec<Recorded>,
    accepted: HashSet<u64>,
    notes: HashMap<(Service, String), u64>,
    latencies: BTreeMap<String, Histogram<u64>>,
}

impl Records {
    pub(super) fn new(keep: Keep) -> Self {
        Self {
            keep,
            state: Mutex::default(),
        }
    }

    /// Whether the next request is kept as a whole.
    pub(super) fn keeps(&self) -> bool {
        match self.keep {
            Keep::All => true,
            Keep::First(count) => self.state().kept.len() < count,
        }
    }

    pub(super) fn add(&self, pushed: Pushed<'_>, complete: Option<Recorded>) {
        let now = Timestamp::now().as_microsecond();
        let message = pushed.identity.map(|id| hash_of((id, pushed.device)));
        let mut state = self.state();
        let State {
            counts, accepted, ..
        } = &mut *state;
        counts.requests += 1;
        match pushed.outcome {
            Outcome::Answered(status) => *counts.answers.entry(status).or_default() += 1,
            Outcome::NotProcessed => counts.not_processed += 1,
            Outcome::NoAnswer => counts.no_answer += 1,
        }
        if !matches!(
            pushed.service,
            Service::FcmTopics | Service::GoogleLogin | Service::HmsLogin | Service::WnsLogin
        ) {
            counts.first_at.get_or_insert(pushed.arrived_us);
            counts.last_at = Some(now);
            if pushed.outcome.is_accepted() {
                counts.accepted += 1;
                if message.is_none_or(|message| accepted.insert(message)) {
                    counts.different += 1;
                }
            }
        }
        if let Some((group, due_us)) = pushed.probe {
            let latency = u64::try_from(pushed.arrived_us - due_us).unwrap_or(0);
            if !state.latencies.contains_key(group) {
                let histogram = Histogram::new_with_bounds(1, HIGHEST_LATENCY_US, 3);
                let histogram = histogram.expect("the bounds are valid");
                state.latencies.insert(group.to_owned(), histogram);
            }
            if let Some(histogram) = state.latencies.get_mut(group) {
                histogram.saturating_record(latency);
            }
        }
        state.kept.extend(complete);
    }

    pub(super) fn note(&self, service: Service, text: String) {
        *self.state().notes.entry((service, text)).or_default() += 1;
    }

    pub(super) fn opened_connection(&self) -> u64 {
        let mut state = self.state();
        state.counts.connections += 1;
        state.counts.connections
    }

    /// The requests that were kept, in the order in which they ended.
    pub fn requests(&self) -> Vec<Recorded> {
        self.state().kept.clone()
    }

    pub fn counts(&self) -> Counts {
        let state = self.state();
        let latencies = state.latencies.iter().map(|(group, histogram)| {
            let latency = Latency {
                count: histogram.len(),
                p50_us: histogram.value_at_quantile(0.5),
                p90_us: histogram.value_at_quantile(0.9),
                p99_us: histogram.value_at_quantile(0.99),
                p999_us: histogram.value_at_quantile(0.999),
                highest_us: histogram.max(),
            };
            (group.clone(), latency)
        });
        Counts {
            latencies: latencies.collect(),
            notes: notes(&state),
            ..state.counts.clone()
        }
    }

    /// What was wrong with the requests so far. Forgets it.
    pub fn take_notes(&self) -> Vec<Note> {
        let mut state = self.state();
        let notes = notes(&state);
        state.notes.clear();
        notes
    }

    /// Starts from zero. The connections stay.
    pub fn clear(&self) {
        *self.state() = State::default();
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What is counted of a request.
pub(super) struct Pushed<'a> {
    pub service: Service,
    pub device: &'a str,
    pub identity: Option<&'a str>,
    /// The group of a benchmark, and when the message was due.
    pub probe: Option<(&'a str, i64)>,
    pub arrived_us: i64,
    pub outcome: Outcome,
}

fn notes(state: &State) -> Vec<Note> {
    let notes = state.notes.iter().map(|((service, text), &count)| Note {
        service: *service,
        text: text.clone(),
        count,
    });
    let mut notes: Vec<_> = notes.collect();
    notes.sort_by(|one, other| (one.service, &one.text).cmp(&(other.service, &other.text)));
    notes
}
