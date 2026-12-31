//! The events, and who wants which of them.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::{self, Debug, Formatter},
    str::FromStr,
    sync::Arc,
};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::value::RawValue;

use super::EventBatch;
use crate::{
    config::{Apps, WebhookConfig},
    message::{Counts, Ended},
    model::{
        AppName, CampaignId, EventBatchId, Lane, MessageId, Millis, Platform, ProviderKind, Status,
        Unknown, timestamp,
    },
    reason::Reason,
};

const MAX_EVENTS: usize = 500;
pub(super) const MAX_BYTES: usize = 256 * 1024;

/// An event of a message names at most this many deliveries.
const MAX_PROBLEMS: usize = 100;

macro_rules! events {
    ($($kind:ident $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub enum EventKind { $($kind,)* }

        impl EventKind {
            pub const ALL: &[Self] = &[$(Self::$kind,)*];

            pub const fn name(self) -> &'static str {
                match self { $(Self::$kind => $name,)* }
            }
        }

        impl FromStr for EventKind {
            type Err = Unknown;

            fn from_str(name: &str) -> Result<Self, Unknown> {
                match name { $($name => Ok(Self::$kind),)* _ => Err(Unknown("event")) }
            }
        }
    };
}

events! {
    MessageAccepted "message.accepted",
    MessageFailed "message.failed",
    MessageExpired "message.expired",
    MessageSkipped "message.skipped",
    MessageCancelled "message.cancelled",
    MessageReplaced "message.replaced",
    MessageDelayed "message.delayed",
    MessageFallback "message.fallback",
    MessageOpened "message.opened",
    DeviceRemoved "device.removed",
    ProviderAlert "provider.alert",
    ProviderRecovered "provider.recovered",
    UserErased "user.erased",
    CampaignStarted "campaign.started",
    CampaignPaused "campaign.paused",
    CampaignResumed "campaign.resumed",
    CampaignFinished "campaign.finished",
    CampaignCancelled "campaign.cancelled",
    CampaignProgress "campaign.progress",
}

impl EventKind {
    /// The event of a message that ended like this.
    fn of(status: Status) -> Option<Self> {
        match status {
            Status::Accepted => Some(Self::MessageAccepted),
            Status::Failed => Some(Self::MessageFailed),
            Status::Expired => Some(Self::MessageExpired),
            Status::Skipped => Some(Self::MessageSkipped),
            Status::Cancelled => Some(Self::MessageCancelled),
            Status::Replaced => Some(Self::MessageReplaced),
            Status::Queued | Status::Waiting | Status::Sending => None,
        }
    }

    /// Whether a webhook gets it only when its `events` name it, because there are as many as messages.
    fn is_off_by_default(self) -> bool {
        matches!(self, Self::MessageAccepted | Self::MessageOpened)
    }
}

/// The events that a webhook gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventFilter(BTreeSet<EventKind>);

impl Default for EventFilter {
    fn default() -> Self {
        let kinds = EventKind::ALL.iter().copied();
        Self(kinds.filter(|kind| !kind.is_off_by_default()).collect())
    }
}

impl EventFilter {
    /// Reads names, and patterns that end in `.*`. Each has to match an event.
    pub fn parse<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Self, Unknown> {
        let mut kinds = BTreeSet::new();
        for name in names {
            if let Some(prefix) = name
                .strip_suffix('*')
                .filter(|prefix| prefix.ends_with('.'))
            {
                let all = EventKind::ALL.iter().copied();
                let mut matching = all
                    .filter(|kind| kind.name().starts_with(prefix))
                    .peekable();
                matching.peek().ok_or(Unknown("event"))?;
                kinds.extend(matching);
            } else {
                kinds.insert(name.parse()?);
            }
        }
        Ok(Self(kinds))
    }

    pub fn wants(&self, kind: EventKind) -> bool {
        self.0.contains(&kind)
    }
}

/// An event on its way to a webhook.
#[derive(Clone, PartialEq, Eq)]
pub struct Event {
    pub webhook: Arc<str>,
    pub lane: Lane,
    pub json: String,
}

/// Without the content, which names users.
impl Debug for Event {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let mut fields = formatter.debug_struct("Event");
        fields.field("webhook", &self.webhook);
        fields.field("lane", &self.lane).finish_non_exhaustive()
    }
}

/// The end of a message as a whole.
pub struct MessageEnded<'a> {
    pub id: MessageId,
    pub app: &'a str,
    pub lane: Lane,
    pub status: Status,
    /// The one that its deliveries share.
    pub reason: Option<Reason>,
    pub recipients: u32,
    pub counts: Counts,
    pub finished_at: Millis,
    /// Those that are known. Others may have ended earlier.
    pub deliveries: &'a [Ended],
    /// Goes back to the caller when its trace is recorded.
    pub traceparent: Option<&'a str>,
}

/// A delivery that a provider makes wait.
pub struct DelayedEvent<'a> {
    pub id: MessageId,
    pub app: &'a str,
    pub lane: Lane,
    pub user: &'a str,
    pub device: &'a str,
    pub reason: Reason,
    pub until: Millis,
    pub at: Millis,
}

/// A device that lost its address without a request of the app for that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedEvent<'a> {
    pub app: &'a str,
    pub user: &'a str,
    pub device: &'a str,
    pub platform: Platform,
    pub reason: Reason,
    pub at: Millis,
}

/// A problem of a target that began or ended.
pub struct AlertEvent<'a> {
    pub app: &'a str,
    pub provider: ProviderKind,
    pub scope: &'a str,
    pub reason: Reason,
    pub count: u64,
    pub since: Millis,
    pub at: Millis,
}

/// Counts reported in campaign webhook events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CampaignEventCounts {
    pub scanned: u64,
    pub devices: u64,
    pub accepted: u64,
    pub failed: u64,
    pub stopped: u64,
}

/// A lifecycle change of a campaign (`started`, `paused`, `resumed`, `finished`, `cancelled`).
pub struct CampaignStateEvent<'a> {
    pub kind: EventKind,
    pub app: &'a str,
    pub id: CampaignId,
    pub name: Option<&'a str>,
    pub reason: Option<Reason>,
    pub counts: CampaignEventCounts,
    pub reasons: &'a BTreeMap<Reason, u64>,
    pub at: Millis,
}

/// Periodic progress update of a running campaign.
pub struct CampaignProgressEvent<'a> {
    pub app: &'a str,
    pub id: CampaignId,
    pub name: Option<&'a str>,
    pub counts: CampaignEventCounts,
    pub per_minute: u64,
    pub at: Millis,
}

/// Fired when a message with `fallback_after` was not opened in time or could not reach the user.
pub struct FallbackEvent<'a> {
    pub app: &'a str,
    pub id: MessageId,
    pub user: &'a str,
    pub reason: Reason,
    pub at: Millis,
}

/// Fired when a user opens a tracked message (off by default unless named in `events`).
pub struct OpenedEvent<'a> {
    pub app: &'a str,
    pub id: MessageId,
    pub user: &'a str,
    pub device: &'a str,
    pub at: Millis,
}

/// Builds events for the webhooks that want them. For the others, nothing is done.
#[derive(Clone, Default)]
pub struct EventBuilder(Arc<HashMap<AppName, (Arc<str>, EventFilter)>>);

impl EventBuilder {
    pub fn new(apps: &Apps, webhooks: &[WebhookConfig]) -> Self {
        let webhooks: BTreeMap<_, _> = webhooks
            .iter()
            .map(|webhook| (&webhook.name, webhook))
            .collect();
        let of_apps = apps.iter().filter_map(|(name, app)| {
            let webhook = webhooks.get(app.webhook.as_ref()?)?;
            let mut filter = webhook.events.clone();
            if app.fallback.is_none() {
                filter.0.remove(&EventKind::MessageFallback);
            }
            Some((name.clone(), (Arc::clone(&webhook.name), filter)))
        });
        Self(Arc::new(of_apps.collect()))
    }

    /// Whether some webhook gets such events of this app.
    pub fn wants(&self, app: &str, kind: EventKind) -> bool {
        self.0
            .get(app)
            .is_some_and(|(_, filter)| filter.wants(kind))
    }

    pub fn message_ended(&self, ended: &MessageEnded<'_>) -> Option<Event> {
        let kind = EventKind::of(ended.status)?;
        self.build(ended.app, kind, ended.lane, ended.finished_at, || {
            let problems = ended.deliveries.iter();
            let problems: Vec<_> = problems
                .filter(|delivery| delivery.status != Status::Accepted)
                .take(MAX_PROBLEMS)
                .map(|delivery| Problem {
                    user: &delivery.user,
                    device: name(&delivery.device),
                    status: delivery.status,
                    reason: delivery.reason.map(Reason::code),
                })
                .collect();
            let not_accepted = ended.counts.failed + ended.counts.stopped;
            MessageData {
                app: ended.app,
                id: ended.id,
                reason: ended.reason.map(Reason::code),
                recipients: ended.recipients,
                counts: ended.counts,
                more_problems: not_accepted.saturating_sub(problems.len() as u32),
                problems,
                traceparent: ended.traceparent.filter(|trace| is_sampled(trace)),
            }
        })
    }

    pub fn message_delayed(&self, delayed: &DelayedEvent<'_>) -> Option<Event> {
        let kind = EventKind::MessageDelayed;
        self.build(delayed.app, kind, delayed.lane, delayed.at, || {
            DelayedData {
                app: delayed.app,
                id: delayed.id,
                user: delayed.user,
                device: name(delayed.device),
                reason: delayed.reason.code(),
                until: timestamp(delayed.until),
            }
        })
    }

    pub fn device_removed(&self, removed: &RemovedEvent<'_>) -> Option<Event> {
        let kind = EventKind::DeviceRemoved;
        self.build(removed.app, kind, Lane::Direct, removed.at, || {
            RemovedData {
                app: removed.app,
                user: removed.user,
                device: removed.device,
                platform: removed.platform,
                reason: removed.reason.code(),
            }
        })
    }

    pub fn alert(&self, alert: &AlertEvent<'_>) -> Option<Event> {
        self.of_alert(EventKind::ProviderAlert, alert)
    }

    pub fn recovered(&self, alert: &AlertEvent<'_>) -> Option<Event> {
        self.of_alert(EventKind::ProviderRecovered, alert)
    }

    fn of_alert(&self, kind: EventKind, alert: &AlertEvent<'_>) -> Option<Event> {
        self.build(alert.app, kind, Lane::Direct, alert.at, || AlertData {
            app: alert.app,
            provider: alert.provider,
            scope: name(alert.scope),
            reason: alert.reason.code(),
            count: alert.count,
            since: timestamp(alert.since),
        })
    }

    pub fn user_erased(&self, app: &str, user: &str, at: Millis) -> Option<Event> {
        let kind = EventKind::UserErased;
        self.build(app, kind, Lane::Direct, at, || ErasedData { app, user })
    }

    pub fn campaign_state(&self, event: &CampaignStateEvent<'_>) -> Option<Event> {
        self.build(event.app, event.kind, Lane::Campaign, event.at, || {
            let reasons = event
                .reasons
                .iter()
                .map(|(reason, count)| (reason.code(), *count))
                .collect();
            CampaignStateData {
                app: event.app,
                id: event.id,
                name: event.name,
                reason: event.reason.map(Reason::code),
                counts: event.counts,
                reasons,
            }
        })
    }

    pub fn campaign_progress(&self, event: &CampaignProgressEvent<'_>) -> Option<Event> {
        self.build(
            event.app,
            EventKind::CampaignProgress,
            Lane::Campaign,
            event.at,
            || CampaignProgressData {
                app: event.app,
                id: event.id,
                name: event.name,
                counts: event.counts,
                per_minute: event.per_minute,
            },
        )
    }

    pub fn message_fallback(&self, event: &FallbackEvent<'_>) -> Option<Event> {
        self.build(
            event.app,
            EventKind::MessageFallback,
            Lane::Direct,
            event.at,
            || FallbackData {
                app: event.app,
                id: event.id,
                user: event.user,
                reason: event.reason.code(),
            },
        )
    }

    pub fn message_opened(&self, event: &OpenedEvent<'_>) -> Option<Event> {
        self.build(
            event.app,
            EventKind::MessageOpened,
            Lane::Direct,
            event.at,
            || OpenedData {
                app: event.app,
                id: event.id,
                user: event.user,
                device: event.device,
            },
        )
    }

    fn build<T: Serialize>(
        &self,
        app: &str,
        kind: EventKind,
        lane: Lane,
        at: Millis,
        data: impl FnOnce() -> T,
    ) -> Option<Event> {
        let (webhook, filter) = self.0.get(app)?;
        if !filter.wants(kind) {
            return None;
        }
        let payload = Payload {
            kind: kind.name(),
            timestamp: timestamp(at),
            data: data(),
        };
        let json = serde_json::to_string(&payload).expect("payloads serialize to JSON");
        Some(Event {
            webhook: Arc::clone(webhook),
            lane,
            json,
        })
    }
}

/// Joins events to as few batches as the limits allow, each for one webhook and lane.
pub fn batches(events: Vec<Event>, now: Millis) -> Vec<EventBatch> {
    let mut groups: BTreeMap<(Arc<str>, Lane), Vec<Event>> = BTreeMap::new();
    for event in events {
        let key = (Arc::clone(&event.webhook), event.lane);
        groups.entry(key).or_default().push(event);
    }
    let mut batches = Vec::new();
    for ((webhook, lane), events) in groups {
        let mut rest = events.as_slice();
        while !rest.is_empty() {
            let mut bytes = 0;
            let fits = |event: &&Event| {
                bytes += event.json.len() + 1;
                bytes <= MAX_BYTES
            };
            let count = rest.iter().take(MAX_EVENTS).take_while(fits).count().max(1);
            let (batch, others) = rest.split_at(count);
            rest = others;
            batches.push(EventBatch {
                id: EventBatchId::new(),
                webhook: Arc::clone(&webhook),
                lane,
                tries: 1,
                count: count as u32,
                body: body(batch, now).into(),
            });
        }
    }
    batches
}

fn body(events: &[Event], now: Millis) -> String {
    let events = events.iter().map(|event| {
        let json: &RawValue = serde_json::from_str(&event.json).expect("an event is JSON");
        json
    });
    let payload = Payload {
        kind: "batch",
        timestamp: timestamp(now),
        data: BatchData {
            events: events.collect(),
        },
    };
    serde_json::to_string(&payload).expect("payloads serialize to JSON")
}

/// `None` for the empty name of what does not have one.
fn name(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

/// Whether the trace of the caller is recorded: the lowest bit of the flags at its end.
fn is_sampled(traceparent: &str) -> bool {
    let flags = traceparent.rsplit('-').next().unwrap_or_default();
    u8::from_str_radix(flags, 16).is_ok_and(|flags| flags & 1 == 1)
}

#[derive(Serialize)]
struct Payload<T> {
    #[serde(rename = "type")]
    kind: &'static str,
    timestamp: Timestamp,
    data: T,
}

#[derive(Serialize)]
struct BatchData<'a> {
    events: Vec<&'a RawValue>,
}

#[derive(Serialize)]
struct MessageData<'a> {
    app: &'a str,
    id: MessageId,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    recipients: u32,
    #[serde(flatten)]
    counts: Counts,
    problems: Vec<Problem<'a>>,
    more_problems: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    traceparent: Option<&'a str>,
}

#[derive(Serialize)]
struct Problem<'a> {
    user: &'a str,
    device: Option<&'a str>,
    status: Status,
    reason: Option<&'static str>,
}

#[derive(Serialize)]
struct DelayedData<'a> {
    app: &'a str,
    id: MessageId,
    user: &'a str,
    device: Option<&'a str>,
    reason: &'static str,
    until: Timestamp,
}

#[derive(Serialize)]
struct RemovedData<'a> {
    app: &'a str,
    user: &'a str,
    device: &'a str,
    platform: Platform,
    reason: &'static str,
}

#[derive(Serialize)]
struct AlertData<'a> {
    app: &'a str,
    provider: ProviderKind,
    scope: Option<&'a str>,
    reason: &'static str,
    count: u64,
    since: Timestamp,
}

#[derive(Serialize)]
struct ErasedData<'a> {
    app: &'a str,
    user: &'a str,
}

#[derive(Serialize)]
struct CampaignStateData<'a> {
    app: &'a str,
    id: CampaignId,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(flatten)]
    counts: CampaignEventCounts,
    reasons: BTreeMap<&'static str, u64>,
}

#[derive(Serialize)]
struct CampaignProgressData<'a> {
    app: &'a str,
    id: CampaignId,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(flatten)]
    counts: CampaignEventCounts,
    per_minute: u64,
}

#[derive(Serialize)]
struct FallbackData<'a> {
    app: &'a str,
    id: MessageId,
    user: &'a str,
    reason: &'static str,
}

#[derive(Serialize)]
struct OpenedData<'a> {
    app: &'a str,
    id: MessageId,
    user: &'a str,
    device: &'a str,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        config::{App, Config},
        testing::{APP, ended},
    };

    const AT: Millis = 1_798_538_400_012;
    const TRACE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    fn builder(events: &[&str]) -> EventBuilder {
        let mut config = Config::for_tests("/unused".as_ref());
        if !events.is_empty() {
            let names = events.iter().copied();
            config.webhooks[0].events = EventFilter::parse(names).unwrap();
        }
        config
            .apps
            .insert("other".into(), App::bare("other").into());
        EventBuilder::new(&config.apps, &config.webhooks)
    }

    fn read(event: Option<Event>) -> Value {
        serde_json::from_str(&event.unwrap().json).unwrap()
    }

    fn message<'a>(status: Status, deliveries: &'a [Ended]) -> MessageEnded<'a> {
        MessageEnded {
            id: MessageId([1; 16]),
            app: APP,
            lane: Lane::Urgent,
            status,
            reason: None,
            recipients: 7,
            counts: Counts::of(deliveries),
            finished_at: AT,
            deliveries,
            traceparent: Some(TRACE),
        }
    }

    #[test]
    fn success_is_reported_only_to_those_who_ask() {
        let accepted = message(Status::Accepted, &[]);
        assert_eq!(builder(&[]).message_ended(&accepted), None);
        let event = builder(&["message.*"]).message_ended(&accepted);
        assert_eq!(read(event)["type"], "message.accepted");
    }

    #[test]
    fn an_app_without_a_webhook_has_no_events() {
        let mut failed = message(Status::Failed, &[]);
        failed.app = "other";
        assert_eq!(builder(&[]).message_ended(&failed), None);
        failed.app = "unknown";
        assert_eq!(builder(&[]).message_ended(&failed), None);
    }

    #[test]
    fn tells_which_deliveries_were_not_accepted() {
        let deliveries = [
            ended("ann", "phone", Status::Accepted, None),
            ended("ann", "old", Status::Failed, Some(Reason::DeviceGone)),
            ended("bob", "", Status::Failed, Some(Reason::NoDevice)),
        ];
        let mut failed = message(Status::Failed, &deliveries);
        failed.counts.stopped = 5;
        failed.reason = Some(Reason::NoDevice);
        let event = builder(&[]).message_ended(&failed);
        assert_eq!(
            read(event),
            json!({
                "type": "message.failed",
                "timestamp": "2026-12-29T10:00:00.012Z",
                "data": {
                    "app": "shop",
                    "id": "msg_01010101010101010101010101010101",
                    "reason": "no_device",
                    "recipients": 7,
                    "accepted": 1,
                    "failed": 2,
                    "stopped": 5,
                    "problems": [
                        { "user": "ann", "device": "old", "status": "failed", "reason": "device_gone" },
                        { "user": "bob", "device": null, "status": "failed", "reason": "no_device" },
                    ],
                    "more_problems": 5,
                    "traceparent": TRACE,
                },
            })
        );
    }

    #[test]
    fn limits_the_deliveries_of_an_event() {
        let one = ended("ann", "phone", Status::Failed, Some(Reason::DeviceGone));
        let deliveries = vec![one; 130];
        let event = read(builder(&[]).message_ended(&message(Status::Failed, &deliveries)));
        assert_eq!(event["data"]["problems"].as_array().unwrap().len(), 100);
        assert_eq!(event["data"]["more_problems"], 30);
    }

    #[test]
    fn builds_the_other_events() {
        let builder = builder(&[]);
        let delayed = builder.message_delayed(&DelayedEvent {
            id: MessageId([1; 16]),
            app: APP,
            lane: Lane::Direct,
            user: "ann",
            device: "phone",
            reason: Reason::ProviderUnavailable,
            until: AT + 900_000,
            at: AT,
        });
        let removed = builder.device_removed(&RemovedEvent {
            app: APP,
            user: "ann",
            device: "phone",
            platform: Platform::Ios,
            reason: Reason::DeviceGone,
            at: AT,
        });
        let alert = AlertEvent {
            app: APP,
            provider: ProviderKind::Apns,
            scope: "sandbox",
            reason: Reason::CredentialsRefused,
            count: 3,
            since: AT,
            at: AT,
        };
        let alert_data = json!({
            "app": "shop", "provider": "apns", "scope": "sandbox", "reason": "credentials_refused",
            "count": 3, "since": "2026-12-29T10:00:00.012Z",
        });
        for (event, kind, data) in [
            (
                delayed,
                "message.delayed",
                json!({
                    "app": "shop", "id": "msg_01010101010101010101010101010101", "user": "ann",
                    "device": "phone", "reason": "provider_unavailable",
                    "until": "2026-12-29T10:15:00.012Z",
                }),
            ),
            (
                removed,
                "device.removed",
                json!({
                    "app": "shop", "user": "ann", "device": "phone", "platform": "ios",
                    "reason": "device_gone",
                }),
            ),
            (builder.alert(&alert), "provider.alert", alert_data.clone()),
            (builder.recovered(&alert), "provider.recovered", alert_data),
            (
                builder.user_erased(APP, "ann", AT),
                "user.erased",
                json!({ "app": "shop", "user": "ann" }),
            ),
        ] {
            let event = read(event);
            assert_eq!(event["type"], kind);
            assert_eq!(event["timestamp"], "2026-12-29T10:00:00.012Z");
            assert_eq!(event["data"], data);
        }
    }

    #[test]
    fn a_batch_has_one_webhook_and_one_lane() {
        let event = |webhook: &str, lane| Event {
            webhook: webhook.into(),
            lane,
            json: r#"{"type":"a"}"#.into(),
        };
        let events = vec![
            event("main", Lane::Direct),
            event("other", Lane::Direct),
            event("main", Lane::Urgent),
            event("main", Lane::Direct),
        ];
        let found = batches(events, AT);
        let kinds: Vec<_> = found
            .iter()
            .map(|batch| (&*batch.webhook, batch.lane, batch.count))
            .collect();
        assert_eq!(
            kinds,
            [
                ("main", Lane::Urgent, 1),
                ("main", Lane::Direct, 2),
                ("other", Lane::Direct, 1),
            ]
        );
        assert_eq!(
            str::from_utf8(&found[1].body).unwrap(),
            r#"{"type":"batch","timestamp":"2026-12-29T10:00:00.012Z","data":{"events":[{"type":"a"},{"type":"a"}]}}"#
        );
    }

    #[test]
    fn a_batch_has_limits() {
        let events = |count, size| {
            let event = Event {
                webhook: "main".into(),
                lane: Lane::Direct,
                json: format!("\"{}\"", "a".repeat(size)),
            };
            let batches = batches(vec![event; count], AT);
            assert!(batches.iter().all(|batch| batch.count > 0));
            batches.iter().map(|batch| batch.count).collect::<Vec<_>>()
        };
        assert_eq!(events(1001, 1), [500, 500, 1]);
        assert_eq!(events(5, 100 * 1024), [2, 2, 1]);
        assert_eq!(events(2, 2 * MAX_BYTES), [1, 1]);
        assert!(batches(Vec::new(), AT).is_empty());
    }

    #[test]
    fn a_filter_names_events_or_groups_of_them() {
        let filter = EventFilter::parse(["message.failed", "provider.*"]).unwrap();
        assert!(filter.wants(EventKind::MessageFailed));
        assert!(filter.wants(EventKind::ProviderRecovered));
        assert!(!filter.wants(EventKind::MessageExpired));
        for wrong in ["message.faild", "*", "message*", "mess.*", ""] {
            assert!(EventFilter::parse([wrong]).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_trace_that_nobody_records_does_not_go_back() {
        for (trace, expected) in [
            (TRACE, true),
            (&TRACE.replace("-01", "-00"), false),
            ("hunter2", false),
            ("", false),
        ] {
            assert_eq!(is_sampled(trace), expected, "{trace}");
        }
    }
}
