//! What a message would do now.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use http::HeaderMap;
use serde_json::Value;

use super::{
    Dispatcher, Records,
    clock::Time,
    loader::{Decided, Devices, Look, MAX_RECIPIENTS, Way},
    outbox::Rehearsal,
};
use crate::{
    campaigns::{BatchContent, Part, effective_speed},
    config::App,
    decision::{End, MessageFacts, Verdict},
    message::{ActivityEvent, Device, InCampaign, Message, Recipient},
    model::{CampaignId, Lane, MessageId, Millis, Platform, ProviderKind},
    providers::{Prepared, Provider, TargetKey},
    reason::Reason,
    rules::{UserCounters, grouping, limits},
    store::{
        Asked, AskedActivity, Audience, Counter, LoadedCounters, LoadedUsers, Store, StoreError,
    },
};

/// What a preview keeps about the targets of its devices.
type Rehearsals = HashMap<TargetKey, Rehearsal>;

#[derive(Debug, Default)]
pub struct Preview {
    pub devices: Vec<PreviewDevice>,
    /// Those that are not in the list.
    pub more: u32,
    pub counts: PreviewCounts,
    pub payloads: Vec<PreviewPayload>,
    pub assumptions: Vec<Assumption>,
}

#[derive(Debug)]
pub struct PreviewDevice {
    pub user: Box<str>,
    /// `None` when the verdict is about the user, and the message names no device.
    pub device: Option<Box<str>>,
    pub provider: Option<ProviderKind>,
    pub verdict: Verdict,
    /// The position of its payload. `None` when it gets nothing.
    pub payload: Option<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PreviewCounts {
    pub send: u32,
    pub wait: u32,
    pub fail: u32,
    pub expire: u32,
    pub skip: u32,
    pub replace: u32,
    pub reasons: BTreeMap<Reason, u32>,
}

/// A request that would go out now, without what differs between devices, above all addresses and keys.
#[derive(Debug)]
pub struct PreviewPayload {
    pub provider: ProviderKind,
    pub size: usize,
    pub limit: usize,
    pub headers: HeaderMap,
    pub body: Value,
}

/// A fact that the preview takes for granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Assumption {
    ProviderDecides,
    TargetStateOfThisNode,
    LaterFacts,
    CountedUntil,
}

impl Assumption {
    pub const fn code(self) -> &'static str {
        match self {
            Self::ProviderDecides => "provider_decides",
            Self::TargetStateOfThisNode => "target_state_of_this_node",
            Self::LaterFacts => "later_facts",
            Self::CountedUntil => "counted_until",
        }
    }

    pub const fn sentence(self) -> &'static str {
        match self {
            Self::ProviderDecides => "The provider can still refuse a message.",
            Self::TargetStateOfThisNode => {
                "A provider is paused or slow on this node, other messages are in front, or the message has too many devices to send all at once. So it may wait, or wait for another time than shown. Other nodes may see it differently."
            }
            Self::LaterFacts => {
                "The campaign or a part of it starts later, and devices, subscriptions and preferences can change until then."
            }
            Self::CountedUntil => {
                "The preview stopped after 5 seconds, so the campaign has more devices than the counts show."
            }
        }
    }
}

/// A campaign that is not stored.
pub struct CampaignPlan<'a> {
    pub app: &'a App,
    pub audience: &'a Audience,
    pub send: BatchContent,
    pub speed: Option<u32>,
    pub parts: Vec<Part>,
}

/// The part of a campaign for a provider and a time, with the devices that were counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CampaignPartPreview {
    pub provider: ProviderKind,
    pub starts_at: Millis,
    pub devices: u64,
}

#[derive(Debug, Default)]
pub struct CampaignPreview {
    pub counts: PreviewCounts,
    /// One for each provider and platform.
    pub payloads: Vec<PreviewPayload>,
    pub parts: Vec<CampaignPartPreview>,
    pub assumptions: Vec<Assumption>,
    /// Whether the counts have the whole audience.
    pub is_complete: bool,
}

impl PreviewCounts {
    fn record(&mut self, verdict: Verdict) {
        let (count, reason) = match verdict {
            Verdict::Send => (&mut self.send, None),
            Verdict::Wait { reason, .. } => (&mut self.wait, Some(reason)),
            Verdict::End { end, reason } => match end {
                End::Failed => (&mut self.fail, Some(reason)),
                End::Expired => (&mut self.expire, Some(reason)),
                End::Skipped => (&mut self.skip, Some(reason)),
                End::Replaced => (&mut self.replace, Some(reason)),
            },
        };
        *count += 1;
        if let Some(reason) = reason {
            *self.reasons.entry(reason).or_default() += 1;
        }
    }
}

impl PreviewPayload {
    fn of(provider: &dyn Provider, prepared: &Prepared, now: Millis) -> Self {
        let (headers, body) = provider.shared(prepared, now);
        let text = || String::from_utf8_lossy(&body).into_owned();
        Self {
            provider: provider.kind(),
            size: prepared.size,
            limit: prepared.limit,
            headers,
            body: serde_json::from_slice(&body).unwrap_or_else(|_| Value::String(text())),
        }
    }
}

impl<R: Records> Dispatcher<R> {
    /// Runs all rules for a message that is not stored, and sends nothing. At most `limit` devices are
    /// in the answer.
    pub async fn preview(&self, message: &Message, limit: usize) -> Result<Preview, StoreError> {
        let mut preview = Preview::default();
        let mut payloads = Vec::<Arc<Prepared>>::new();
        let mut rehearsals = Rehearsals::new();
        let add = |recipient: &Recipient, decided: Decided<'_>, now: Time| {
            preview.counts.record(decided.verdict);
            let payload = to_send(&decided).map(|way| {
                let is_it = |other: &Arc<Prepared>| Arc::ptr_eq(other, &way.prepared);
                payloads.iter().position(is_it).unwrap_or_else(|| {
                    let payload = PreviewPayload::of(&**way.provider, &way.prepared, now.millis);
                    preview.payloads.push(payload);
                    payloads.push(Arc::clone(&way.prepared));
                    payloads.len() - 1
                })
            });
            if preview.devices.len() == limit {
                preview.more += 1;
                return;
            }
            let provider = decided.device.as_ref().and_then(Device::provider);
            let device = decided.device.map(|device| device.id);
            preview.devices.push(PreviewDevice {
                user: recipient.user.clone(),
                provider,
                device: device.or_else(|| recipient.device.clone()),
                verdict: decided.verdict,
                payload,
            });
        };
        self.rehearse(message, Time::now, &mut rehearsals, add)
            .await?;
        let goes_out = preview.counts.send + preview.counts.wait > 0;
        // Those that wait to be loaded can be for any target. Without room, this message waits in the
        // table, behind those of all apps.
        let (app, lane) = (&message.app, message.lane);
        let free = self.intake.budget.free(lane);
        let is_loader_busy = self.targets.holds(app, lane).is_some()
            || self.intake.queue(lane).has(app)
            || free.count == 0
            || free.bytes < message.memory();
        let is_uncertain = self.is_uncertain(&rehearsals) || (is_loader_busy && goes_out);
        preview.assumptions = those_that_hold([
            (Assumption::ProviderDecides, goes_out),
            (Assumption::TargetStateOfThisNode, is_uncertain),
        ]);
        Ok(preview)
    }

    /// Asks for the decision about each recipient of a message as if it was sent at `time`, and passes
    /// each on to `add`.
    async fn rehearse<'a>(
        &'a self,
        message: &'a Message,
        time: impl Fn() -> Time + Send,
        rehearsals: &mut Rehearsals,
        mut add: impl FnMut(&Recipient, Decided<'a>, Time) + Send,
    ) -> Result<(), StoreError> {
        let app = &message.app;
        let app_rules = self.hub.rules.of(app);
        let needs = app_rules.needs(message);
        let mut look = Look::new(message, self.hub.providers_of(app), app_rules, false);
        let mut simulated_counters = LoadedCounters::default();
        let source = Some(message.campaign.map_or(message.id.0, |c| c.id.0));
        let group_name = app_rules
            .grouping
            .as_ref()
            .zip(message.options.as_deref().and_then(|o| o.group.as_deref()))
            .map(|(cfg, name)| {
                (
                    grouping::counter_name(name),
                    crate::model::millis(cfg.window),
                )
            });
        let matching_limits: Vec<_> = limits::matching_limits(message, &app_rules.limits)
            .map(|limit| (limits::counter_name(limit), limits::period_ms(limit.per)))
            .collect();
        for recipients in message.recipients.chunks(MAX_RECIPIENTS) {
            let asked = recipients.iter().map(|recipient| Asked {
                app,
                user: &recipient.user,
                device: recipient.device.as_deref(),
            });
            let asked: Vec<_> = asked.collect();
            // Urgent messages do not wait for a preview.
            let lane = Lane::Direct;
            let mut devices =
                Devices::read(&self.records, lane, &asked, needs.zone_and_language).await?;
            let mut users = LoadedUsers::default();
            if needs.users {
                let mut names: Vec<_> = asked.iter().map(|asked| (asked.app, asked.user)).collect();
                names.sort_unstable();
                names.dedup();
                users = self.records.load_users(lane, &names).await?;
            }
            let activities = if needs.activities
                && let Some(activity) = message
                    .content
                    .extras
                    .as_deref()
                    .and_then(|extras| extras.activity.as_ref())
            {
                let is_start = activity.event == ActivityEvent::Start;
                let asked_activities: Vec<_> = recipients
                    .iter()
                    .map(|recipient| AskedActivity {
                        app,
                        user: &recipient.user,
                        device: recipient.device.as_deref(),
                        kind: if recipient.user.is_empty() {
                            ""
                        } else {
                            &activity.kind
                        },
                        name: if is_start && !recipient.user.is_empty() {
                            ""
                        } else {
                            &activity.name
                        },
                    })
                    .collect();
                self.records
                    .load_activities(lane, &asked_activities)
                    .await?
            } else {
                Vec::new()
            };
            let now = time();
            if needs.counters {
                let mut counter_keys: Vec<(&crate::model::AppName, &str, &str)> = Vec::new();
                for recipient in recipients {
                    if let Some((ref name, _)) = group_name {
                        counter_keys.push((app, &recipient.user, name));
                    }
                    for (name, _) in &matching_limits {
                        counter_keys.push((app, &recipient.user, name));
                    }
                }
                counter_keys.sort_unstable();
                counter_keys.dedup();
                let loaded = self.records.read_counters(lane, &counter_keys).await?;
                for (key, value) in loaded {
                    simulated_counters.entry(key).or_insert(value);
                }
            }
            let mut state_of = |way: &Way<'_>, device: &Device, facts: &MessageFacts| {
                let new = || {
                    let mut target = way.provider.connection_to(&way.target);
                    if self.targets.is_known_server(&way.target) {
                        target.is_known_server = true;
                    }
                    Rehearsal::new(&target, &**way.provider, &self.hub)
                };
                let rehearsal = rehearsals.entry(way.target.clone()).or_insert_with(new);
                let open = self.targets.find(&way.target);
                rehearsal.state_for(open.as_deref(), device, facts, now, &self.hub)
            };
            let (mut of_user, mut decided) = (Vec::new(), Vec::new());
            let mut user_counters = UserCounters::new();
            for (position, recipient) in recipients.iter().enumerate() {
                devices.take(position, &mut of_user);
                let user_row = (!users.is_empty())
                    .then(|| users.get(&(app.clone(), recipient.user.clone())))
                    .flatten();
                user_counters.clear();
                if needs.counters {
                    if let Some((ref name, period_ms)) = group_name {
                        let key = (app.clone(), recipient.user.clone(), name.clone());
                        let current = simulated_counters.get(&key).copied();
                        let next = Counter::after(current, period_ms, 1, source, now.millis);
                        user_counters.insert(name.clone(), next);
                    }
                    for (name, period_ms) in &matching_limits {
                        let key = (app.clone(), recipient.user.clone(), name.clone());
                        let current = simulated_counters.get(&key).copied();
                        let next = Counter::after(current, *period_ms, 1, source, now.millis);
                        user_counters.insert(name.clone(), next);
                    }
                }
                look.decide(
                    recipient,
                    &mut of_user,
                    user_row,
                    &user_counters,
                    &activities,
                    now.millis,
                    &mut state_of,
                    &mut decided,
                );
                // Advance the in-memory preview counters only when the message actually reached
                // the corresponding rule (matching the real two-pass counter flow).
                if needs.counters {
                    let reached_limits = decided.iter().any(|d| {
                        matches!(
                            d.verdict,
                            Verdict::Send
                                | Verdict::End {
                                    reason: Reason::LimitReached,
                                    ..
                                }
                        ) || (d.device.is_some())
                    });
                    let reached_group = reached_limits
                        || decided.iter().any(|d| {
                            matches!(
                                d.verdict,
                                Verdict::Wait {
                                    reason: Reason::Grouping,
                                    ..
                                }
                            )
                        });
                    if reached_group
                        && let Some((ref name, _)) = group_name
                        && let Some(&next) = user_counters.get(name)
                    {
                        simulated_counters
                            .insert((app.clone(), recipient.user.clone(), name.clone()), next);
                    }
                    if reached_limits {
                        for (name, _) in &matching_limits {
                            if let Some(&next) = user_counters.get(name) {
                                simulated_counters.insert(
                                    (app.clone(), recipient.user.clone(), name.clone()),
                                    next,
                                );
                            }
                        }
                    }
                }
                for decided in decided.drain(..) {
                    add(recipient, decided, now);
                }
            }
        }
        Ok(())
    }

    fn is_uncertain(&self, rehearsals: &Rehearsals) -> bool {
        rehearsals.values().any(Rehearsal::is_uncertain)
            || !self.targets.have_room_for(rehearsals.keys())
    }
}

/// How the message gets to the device, now or after a wait.
fn to_send<'a, 'b>(decided: &'b Decided<'a>) -> Option<&'b Way<'a>> {
    let is_end = matches!(decided.verdict, Verdict::End { .. });
    decided.way.as_ref().filter(|_| !is_end)
}

fn those_that_hold<const N: usize>(assumptions: [(Assumption, bool); N]) -> Vec<Assumption> {
    let assumptions = assumptions.into_iter().filter(|(_, holds)| *holds);
    assumptions.map(|(assumption, _)| assumption).collect()
}

impl Dispatcher<Store> {
    /// Does what a campaign would do, page after page, without storing or sending anything. After
    /// `budget`, it stops with what it has counted until then.
    pub async fn preview_campaign(
        &self,
        plan: &CampaignPlan<'_>,
        budget: Duration,
    ) -> Result<CampaignPreview, StoreError> {
        let began_at = Instant::now();
        let now = Time::now().millis;
        let id = CampaignId::first_at(now);
        let app = &plan.send.app;
        let mut preview = CampaignPreview {
            parts: plan
                .parts
                .iter()
                .map(|part| CampaignPartPreview {
                    provider: part.provider,
                    starts_at: part.starts_at,
                    devices: 0,
                })
                .collect(),
            ..CampaignPreview::default()
        };
        let mut shown = Vec::<(ProviderKind, Platform, Option<Box<str>>)>::new();
        let mut is_uncertain = false;
        let mut parts = PartFinder::new(&plan.parts);
        let mut after = None;
        'pages: loop {
            let part_of = |provider, zone: Option<&str>| parts.find(provider, zone);
            let page = self
                .records
                .tagged_page(app, plan.audience, after.as_ref(), part_of)
                .await?;
            let mut of_parts = BTreeMap::<usize, Vec<Recipient>>::new();
            for (recipient, part) in page.entries {
                of_parts.entry(part).or_default().push(recipient);
            }
            let mut of_parts = of_parts.into_iter().peekable();
            while let Some((index, recipients)) = of_parts.next() {
                let part = &plan.parts[index];
                let counted = &mut preview.parts[index].devices;
                // The speed of the campaign lets later pages go out later.
                let speed = effective_speed(plan.speed, Some(plan.app), part.provider);
                let ahead = *counted * 60_000;
                let delay = speed.map_or(0, |speed| ahead / u64::from(speed));
                let at = part.starts_at.max(now) + delay as Millis;
                *counted += recipients.len() as u64;
                let place = InCampaign {
                    id,
                    part: part.number,
                    batch: 0,
                };
                let batch_id = MessageId::first_at(at);
                let message = plan
                    .send
                    .message(batch_id, place, part.starts_at, recipients);
                // Batches go out one after the other, so each page has the targets for itself.
                let mut rehearsals = Rehearsals::new();
                let add = |_: &Recipient, decided: Decided<'_>, now: Time| {
                    preview.counts.record(decided.verdict);
                    let Some((way, device)) = to_send(&decided).zip(decided.device.as_ref()) else {
                        return;
                    };
                    let language = crate::templates::match_language(
                        &message.content,
                        device.language.as_deref(),
                    );
                    let is_shown = shown.iter().any(|(provider, platform, lang)| {
                        *provider == way.provider.kind()
                            && *platform == device.platform
                            && lang.as_deref() == language
                    });
                    if !is_shown {
                        shown.push((
                            way.provider.kind(),
                            device.platform,
                            language.map(Box::from),
                        ));
                        let payload =
                            PreviewPayload::of(&**way.provider, &way.prepared, now.millis);
                        preview.payloads.push(payload);
                    }
                };
                let time = || Time::now().not_before(at);
                self.rehearse(&message, time, &mut rehearsals, add).await?;
                is_uncertain |= self.is_uncertain(&rehearsals)
                    || (at <= now && self.targets.holds_campaign(app, part.provider).is_some());
                if of_parts.peek().is_some() && began_at.elapsed() >= budget {
                    break 'pages;
                }
            }
            after = page.last;
            preview.is_complete = after.is_none();
            if preview.is_complete || began_at.elapsed() >= budget {
                break;
            }
        }

        // Most of the world's time zones have no device of the audience.
        let mut parts = plan.parts.iter();
        preview.parts.retain(|counted| {
            let has_zones = parts.next().is_some_and(|part| part.zones.is_some());
            !has_zones || counted.devices > 0
        });
        let goes_out = preview.counts.send + preview.counts.wait > 0;
        let starts_later = preview.parts.iter().any(|part| part.starts_at > now);
        preview.assumptions = those_that_hold([
            (Assumption::ProviderDecides, goes_out),
            (Assumption::TargetStateOfThisNode, is_uncertain),
            (Assumption::LaterFacts, starts_later),
            (Assumption::CountedUntil, !preview.is_complete),
        ]);
        Ok(preview)
    }
}

/// Finds the part of a campaign for a device. It remembers the time zones, because a campaign can have
/// parts for all of the world, and an audience has the same few again and again.
struct PartFinder<'a> {
    parts: &'a [Part],
    known: HashMap<(ProviderKind, Option<Box<str>>), Option<usize>>,
}

/// Devices can name any time zone, so there is no end to them.
const MAX_KNOWN_ZONES: usize = 2_000;

impl<'a> PartFinder<'a> {
    fn new(parts: &'a [Part]) -> Self {
        Self {
            parts,
            known: HashMap::new(),
        }
    }

    fn find(&mut self, provider: ProviderKind, zone: Option<&str>) -> Option<usize> {
        let key = (provider, zone.map(Into::into));
        if let Some(found) = self.known.get(&key) {
            return *found;
        }
        let found = self.parts.iter().position(|part| {
            let zones = part.zones.as_ref();
            part.provider == provider && zones.is_none_or(|zones| zones.matches(zone))
        });
        if self.known.len() < MAX_KNOWN_ZONES {
            self.known.insert(key, found);
        }
        found
    }
}
