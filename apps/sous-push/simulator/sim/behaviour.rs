//! What the simulated services do on purpose: delays, failures and limits.

use std::{
    borrow::Cow,
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    ops::RangeInclusive,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    Apns,
    ApnsSandbox,
    ApnsChannels,
    Fcm,
    /// The topics of devices.
    FcmTopics,
    GoogleLogin,
    WebPush,
    Hms,
    HmsLogin,
    Harmonyos,
    UbuntuTouch,
    Wns,
    WnsLogin,
}

impl Service {
    /// The service behind a name of the real ones. All other names are push services for the web.
    pub(super) fn of_host(host: Option<&str>) -> Self {
        match host {
            Some("api.push.apple.com") => Self::Apns,
            Some("api.sandbox.push.apple.com") => Self::ApnsSandbox,
            Some(
                "api-manage-broadcast.push.apple.com"
                | "api-manage-broadcast.sandbox.push.apple.com",
            ) => Self::ApnsChannels,
            Some("fcm.googleapis.com") => Self::Fcm,
            Some("oauth2.googleapis.com") => Self::GoogleLogin,
            Some("push-api.cloud.huawei.com") => Self::Hms,
            Some("oauth-login.cloud.huawei.com") => Self::HmsLogin,
            Some("push.ubports.com") => Self::UbuntuTouch,
            Some("login.microsoftonline.com") => Self::WnsLogin,
            Some(host) if host.ends_with(".notify.windows.com") => Self::Wns,
            _ => Self::WebPush,
        }
    }

    /// Some providers share one host across push delivery and OAuth login or versions.
    pub(super) fn of_path(self, path: &str) -> Self {
        match self {
            Self::Fcm if path == "/token" => Self::GoogleLogin,
            Self::Fcm if path.starts_with("/wp/") => Self::WebPush,
            Self::Fcm if path.contains("/registrations/") => Self::FcmTopics,
            Self::Hms if path.starts_with("/oauth2/") => Self::HmsLogin,
            Self::Hms if path.starts_with("/v3/") => Self::Harmonyos,
            Self::Wns if path.contains("/oauth2/") => Self::WnsLogin,
            service => service,
        }
    }
}

/// The answer to one request.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(Cow<'static, str>, Cow<'static, str>)>,
    #[serde(default)]
    pub body: Cow<'static, str>,
}

impl Answer {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Cow::Borrowed(""),
        }
    }

    pub fn header(
        mut self,
        name: impl Into<Cow<'static, str>>,
        value: impl Into<Cow<'static, str>>,
    ) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn body(mut self, body: impl Into<Cow<'static, str>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn json(self, body: &serde_json::Value) -> Self {
        self.header("content-type", "application/json")
            .body(body.to_string())
    }

    pub fn retry_after(self, seconds: u32) -> Self {
        self.header("retry-after", seconds.to_string())
    }
}

/// How a request ends.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Answer(Answer),
    /// The connection is about to end, and the server says so with this text. The request of the
    /// rule is refused with it, unless it has an answer.
    GoAway {
        text: Cow<'static, str>,
        answer: Option<Answer>,
    },
    /// The stream is refused before the request was looked at.
    Refuse,
    /// The stream ends after the request arrived.
    Reset,
    /// No answer ever comes.
    Silence,
    /// The connection ends without a word after the request arrived.
    Close,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Matching {
    Any,
    /// A device token, a Firebase ID or the number of a subscription.
    Device(String),
    /// A part of the devices, always the same ones.
    ShareOfDevices(f64),
    /// A part of the requests, evenly spread.
    ShareOfRequests(f64),
}

/// The first rule that matches a correct request decides how it ends.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub service: Option<Service>,
    pub matching: Matching,
    pub ending: Ending,
    /// How often it applies. Always by default.
    pub times: Option<u64>,
}

impl Rule {
    pub fn new(service: Service, ending: Ending) -> Self {
        Self {
            service: Some(service),
            matching: Matching::Any,
            ending,
            times: None,
        }
    }

    pub fn answer(service: Service, answer: Answer) -> Self {
        Self::new(service, Ending::Answer(answer))
    }

    pub fn device(mut self, device: impl Into<String>) -> Self {
        self.matching = Matching::Device(device.into());
        self
    }

    pub fn times(mut self, times: u64) -> Self {
        self.times = Some(times);
        self
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Behaviour {
    /// Before each answer, evenly spread between both.
    pub delay_ms: RangeInclusive<u64>,
    /// Concurrent streams of a connection.
    pub streams: u32,
    /// Those of a connection to APNs before its first valid token.
    pub first_streams: u32,
    /// A part of the devices that are gone.
    pub gone_share: f64,
    pub rules: Vec<Rule>,
    pub limits: Limits,
    pub access_token_seconds: u32,
    /// APNs ends a connection sooner after bad device tokens.
    pub bad_tokens_per_connection: Option<u32>,
    /// The topics of devices in Firebase. The others have none.
    pub topics: HashMap<String, Vec<String>>,
    /// FCM may answer with fewer topics than a page can have.
    pub topics_per_page: usize,
}

/// The quotas of FCM.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub project_per_minute: Option<u32>,
    pub device_per_minute: Option<u32>,
    /// Comes with the answer about the quota of the project.
    pub retry_after_seconds: Option<u32>,
}

impl Default for Behaviour {
    fn default() -> Self {
        Self {
            delay_ms: 0..=0,
            streams: 100,
            first_streams: 1,
            gone_share: 0.0,
            rules: Vec::new(),
            limits: Limits::default(),
            access_token_seconds: 3599,
            bad_tokens_per_connection: None,
            topics: HashMap::new(),
            topics_per_page: 2000,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            project_per_minute: Some(600_000),
            device_per_minute: Some(240),
            retry_after_seconds: None,
        }
    }
}

impl Behaviour {
    pub(super) fn delay(&self) -> Duration {
        Duration::from_millis(fastrand::u64(self.delay_ms.clone()))
    }

    pub(super) fn is_gone(&self, device: &str) -> bool {
        is_in_share(device, self.gone_share)
    }
}

/// A behaviour and how often its rules applied.
pub(super) struct Current {
    pub behaviour: Behaviour,
    uses: Mutex<Vec<Uses>>,
}

#[derive(Clone, Default)]
struct Uses {
    requests: u64,
    applied: u64,
}

impl Current {
    pub fn new(behaviour: Behaviour) -> Self {
        Self {
            uses: Mutex::new(vec![Uses::default(); behaviour.rules.len()]),
            behaviour,
        }
    }

    pub fn ending(&self, service: Service, device: &str) -> Option<Ending> {
        let rules = &self.behaviour.rules;
        if rules.is_empty() {
            return None;
        }
        let mut uses = self.uses.lock().unwrap_or_else(PoisonError::into_inner);
        for (rule, uses) in rules.iter().zip(uses.iter_mut()) {
            if rule.service.is_some_and(|wanted| wanted != service) {
                continue;
            }
            uses.requests += 1;
            let is_matching = match &rule.matching {
                Matching::Any => true,
                Matching::Device(wanted) => wanted == device,
                Matching::ShareOfDevices(share) => is_in_share(device, *share),
                Matching::ShareOfRequests(share) => {
                    let due = |requests: u64| (requests as f64 * share) as u64;
                    due(uses.requests) > due(uses.requests - 1)
                }
            };
            if is_matching && rule.times.is_none_or(|times| uses.applied < times) {
                uses.applied += 1;
                return Some(rule.ending.clone());
            }
        }
        None
    }
}

pub(super) fn hash_of(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn is_in_share(device: &str, share: f64) -> bool {
    share > 0.0 && (hash_of(device) as f64 / u64::MAX as f64) < share
}
