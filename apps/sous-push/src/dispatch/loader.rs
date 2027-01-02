//! Reads the devices of many recipients at once, asks for the decision about each, and prepares every
//! message once for all its devices of the same kind.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    iter::Peekable,
    mem,
    ops::Range,
    panic::AssertUnwindSafe,
    slice,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
    vec,
};

use futures_util::FutureExt;
use opentelemetry::{
    KeyValue,
    trace::{SpanKind, TraceContextExt},
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{
    Dispatcher, Hub, Records, Unanswered,
    budget::{Portion, Size},
    clock::Time,
    delivery::{Delivery, History, after, facts_of},
    guard::{guarded, log_mistake},
    intake::Item,
    outbox::TargetWork,
    targets::Targets,
    tracker::{DELIVERY_BYTES, Note, Tracked},
};
use crate::{
    campaigns::postponed::Postponed,
    clears,
    decision::{
        DeviceFacts, End, MessageFacts, TargetState, Verdict, decide_device, decide_message,
        decide_user, is_registered,
    },
    locks::lock,
    message::{ActivityEvent, Address, Device, Ended, Environment, Message, Recipient},
    model::{
        AppName, Lane, MessageId, Millis, NodeId, Platform, ProviderKind, ReplaceId, Status,
        Urgency,
    },
    providers::{About, Prepared, Provider, TargetKey, Variant},
    reason::{Reason, Refusal},
    rules::{AppRules, Needs, UserCounters, grouping, limits},
    store::{
        ActivityToken, Asked, AskedActivity, Counter, CounterAsk, HandledBefore, NewWait, Obsolete,
        ShownAgain, StoreError, UserRow,
    },
    story::Entry,
};

static EMPTY_COUNTERS: LazyLock<UserCounters> = LazyLock::new(UserCounters::new);

/// The recipients of one read.
pub const MAX_RECIPIENTS: usize = 1_000;

/// About as many devices should be in memory at once.
const MAX_DEVICES: usize = 4_096;

/// The memory for deliveries that is taken at once for the recipients of a message.
const PLACES_AT_ONCE: usize = 256;

/// How soon the messages of an app are looked at again whose targets have all that they can have.
const HOLD_TIME: Duration = Duration::from_millis(100);

/// How long a message waits when there are too many targets.
const ROOM_WAIT: Duration = Duration::from_secs(5);

/// Decides about the recipients of one message. Sending and the preview both use it.
pub struct Look<'a> {
    message: &'a Message,
    facts: MessageFacts,
    rules: &'a AppRules,
    /// True when re-evaluating a device-level wait (`waiting.provider` is set), which has already
    /// passed user rules 4–10.
    passed_user_rules: bool,
    /// True when this message is waking from a `Reason::Grouping` wait, so Rule 9 lets it pass
    /// and its payload renders using `Variant.grouped = Some(count)`.
    was_grouping_wait: bool,
    /// Those of the app.
    providers: &'a [Arc<dyn Provider>],
    prepared: Vec<(ProviderKind, Variant, Result<Arc<Prepared>, Refusal>)>,
}

/// The verdict about a device, or about a user as a whole.
pub struct Decided<'a> {
    pub verdict: Verdict,
    pub device: Option<Device>,
    /// How the message gets to the device. `None` for an end, and when the device cannot be read.
    pub way: Option<Way<'a>>,
    /// Live Activity push token for this device, if any.
    pub activity_token: Option<Box<str>>,
    /// Live Activity kind from the matched row in `activities`, if any.
    pub activity_kind: Option<Box<str>>,
}

pub struct Way<'a> {
    pub provider: &'a Arc<dyn Provider>,
    pub target: TargetKey,
    pub prepared: Arc<Prepared>,
}

impl<'a> Look<'a> {
    /// `providers` is `None` for an app that is not in the configuration any more.
    pub fn new(
        message: &'a Message,
        providers: Option<&'a [Arc<dyn Provider>]>,
        rules: &'a AppRules,
        passed_user_rules: bool,
    ) -> Self {
        Self {
            facts: facts_of(message, providers.is_some()),
            message,
            rules,
            passed_user_rules,
            was_grouping_wait: false,
            providers: providers.unwrap_or_default(),
            prepared: Vec::new(),
        }
    }

    /// Whether notifications of the app clear what the user has read.
    fn clears_everywhere(&self) -> bool {
        self.rules.clear_everywhere.is_some()
    }

    /// Marks this evaluation as resuming from a `Reason::Grouping` wait.
    pub fn after_grouping_wait(mut self) -> Self {
        self.was_grouping_wait = true;
        self
    }

    /// Adds the verdict about a recipient with these devices to `decided`, or one for each device that
    /// it can reach. `state_of` tells about the target of a device.
    #[allow(clippy::too_many_arguments)]
    pub fn decide(
        &mut self,
        recipient: &Recipient,
        devices: &mut Vec<Device>,
        user_row: Option<&UserRow>,
        counters: &UserCounters,
        activities: &[ActivityToken],
        now: Millis,
        mut state_of: impl FnMut(&Way<'a>, &Device, &MessageFacts) -> TargetState,
        decided: &mut Vec<Decided<'a>>,
    ) {
        let mut verdict = decide_message(&self.facts, now);
        // Broadcast Live Activity channel recipient: `["", "<channel_name>"]`.
        if let Some(activity) = self
            .message
            .content
            .extras
            .as_deref()
            .and_then(|extras| extras.activity.as_ref())
            && recipient.user.is_empty()
            && activity.event != ActivityEvent::Start
            && activity.channel.is_some()
        {
            if verdict != Verdict::Send {
                decided.push(Decided {
                    verdict,
                    device: None,
                    way: None,
                    activity_token: None,
                    activity_kind: None,
                });
                return;
            }
            let channels: Vec<&ActivityToken> = activities
                .iter()
                .filter(|token| {
                    token.app == self.message.app
                        && token.user.is_empty()
                        && token.name == activity.name
                        && activity
                            .channel
                            .as_deref()
                            .is_none_or(|id| *token.token == *id)
                })
                .collect();
            if channels.is_empty() {
                decided.push(Decided {
                    verdict: Verdict::End {
                        end: End::Skipped,
                        reason: Reason::ActivityUnknown,
                    },
                    device: None,
                    way: None,
                    activity_token: None,
                    activity_kind: None,
                });
                return;
            }
            for channel in channels {
                let device = Device {
                    user: "".into(),
                    id: channel.device.clone(),
                    platform: Platform::Ios,
                    address: Some(Address::Apns {
                        token: channel.token.clone(),
                        environment: channel.environment.unwrap_or(Environment::Production),
                    }),
                    removed: None,
                    language: None,
                    time_zone: None,
                    registered_at: 0,
                    encryption: None,
                    is_confirmed: true,
                };
                decided.push(self.decide_device(device, &[], None, now, &mut state_of));
            }
            return;
        }
        if verdict == Verdict::Send {
            let user = self.rules.facts(
                self.message,
                devices,
                recipient.device.as_deref(),
                user_row,
                counters,
                self.passed_user_rules,
                self.was_grouping_wait,
                now,
            );
            verdict = decide_user(&self.facts, &user, now);
        }
        if verdict == Verdict::Send {
            let grouped = grouping::grouped_count(
                self.message,
                self.rules.grouping.as_ref(),
                counters,
                self.was_grouping_wait,
            );
            let devices = devices.drain(..).filter(is_registered);
            decided.extend(
                devices.map(|device| {
                    self.decide_device(device, activities, grouped, now, &mut state_of)
                }),
            );
        } else {
            decided.push(Decided {
                verdict,
                device: None,
                way: None,
                activity_token: None,
                activity_kind: None,
            });
        }
    }

    /// Decides about a device that is registered.
    fn decide_device(
        &mut self,
        device: Device,
        activities: &[ActivityToken],
        grouped: Option<u32>,
        now: Millis,
        mut state_of: impl FnMut(&Way<'a>, &Device, &MessageFacts) -> TargetState,
    ) -> Decided<'a> {
        let mut providers = self.providers.iter();
        let provider = providers.find(|provider| Some(provider.kind()) == device.provider());
        let id = self.message.id;
        let encryption_required = self
            .rules
            .encryption
            .as_ref()
            .is_some_and(|enc| enc.required);
        let is_supported =
            crate::rich::is_supported_for(&self.message.content, &device, encryption_required);
        let activity = self
            .message
            .content
            .extras
            .as_deref()
            .and_then(|extras| extras.activity.as_ref());
        let is_broadcast =
            activity.is_some_and(|a| a.event != ActivityEvent::Start && a.channel.is_some());
        let (activity_unknown, activity_token, activity_kind) = match activity {
            Some(activity) if !is_broadcast && provider.is_some() && is_supported => {
                let lookup_name = match activity.event {
                    ActivityEvent::Start => "",
                    ActivityEvent::Update | ActivityEvent::End => &*activity.name,
                };
                match activities.iter().find(|token| {
                    token.app == self.message.app
                        && token.user == device.user
                        && token.device == device.id
                        && token.name.as_ref() == lookup_name
                        && (activity.kind.is_empty() || token.kind == activity.kind)
                }) {
                    Some(matched) => (
                        false,
                        Some(matched.token.clone()),
                        Some(matched.kind.clone()),
                    ),
                    None => (true, None, None),
                }
            }
            _ => (false, None, None),
        };
        let sealing = match provider {
            Some(provider) if is_supported && !activity_unknown => crate::sealing::device_sealing(
                &self.message.content,
                provider.kind(),
                &device,
                self.rules.encryption.as_ref(),
            ),
            _ => crate::sealing::DeviceSealing {
                is_sealed: false,
                problem: None,
            },
        };
        let found = provider
            .filter(|_| is_supported && !activity_unknown && sealing.problem.is_none())
            .map(|provider| {
                guarded(id, || {
                    let way = self.way_to(&device, provider, grouped, sealing.is_sealed)?;
                    let state = state_of(&way, &device, &self.facts);
                    Ok((way, state))
                })
            });
        let (found, refusal) = match found.transpose() {
            Ok(found) => (found, None),
            Err(refusal) => (None, Some(refusal)),
        };
        let (way, state) = found.unzip();
        let facts = DeviceFacts {
            device: &device,
            is_configured: provider.is_some(),
            is_supported,
            activity_unknown,
            encryption_problem: sealing.problem,
            refusal: refusal.as_ref(),
        };
        let verdict = decide_device(&self.facts, &facts, &state.unwrap_or_default(), now);
        Decided {
            verdict,
            device: Some(device),
            way,
            activity_token,
            activity_kind,
        }
    }

    fn way_to(
        &mut self,
        device: &Device,
        provider: &'a Arc<dyn Provider>,
        grouped: Option<u32>,
        is_sealed: bool,
    ) -> Result<Way<'a>, Refusal> {
        Ok(Way {
            provider,
            target: provider.target(device)?,
            prepared: self.prepare(provider, device, grouped, is_sealed)?,
        })
    }

    fn prepare(
        &mut self,
        provider: &Arc<dyn Provider>,
        device: &Device,
        grouped: Option<u32>,
        is_sealed: bool,
    ) -> Result<Arc<Prepared>, Refusal> {
        let kind = provider.kind();
        let fallback = self
            .rules
            .templates
            .as_ref()
            .map(|templates| templates.fallback_language.as_ref());
        let language = if is_sealed {
            crate::sealing::match_language(
                device.language.as_deref(),
                &self.message.content,
                grouped,
                self.rules.grouping.as_ref(),
                self.rules.encryption.as_ref(),
                fallback,
            )
        } else if grouped.is_some() {
            self.rules.grouping.as_ref().and_then(|config| {
                grouping::match_language(&config.text, device.language.as_deref(), fallback)
            })
        } else {
            crate::templates::match_language(&self.message.content, device.language.as_deref())
        };
        let is_it = |other: &&(ProviderKind, Variant, _)| {
            other.0 == kind
                && other.1.platform == device.platform
                && other.1.language.as_deref() == language
                && other.1.grouped == grouped
                && other.1.is_sealed == is_sealed
        };
        if let Some((_, _, prepared)) = self.prepared.iter().find(is_it) {
            return prepared.clone();
        }
        let variant = Variant {
            platform: device.platform,
            language: language.map(Box::from),
            grouped,
            is_sealed,
        };
        let about = About::from(self.message);
        let prepare = || provider.prepare(&self.message.content, &about, variant.clone());
        // Here, so that a panic is not repeated for each device.
        let prepared = guarded(self.message.id, prepare).map(Arc::new);
        self.prepared.push((kind, variant, prepared.clone()));
        prepared
    }
}

/// The devices of recipients in their order.
pub struct Devices(Peekable<vec::IntoIter<(u32, Device)>>);

impl Default for Devices {
    fn default() -> Self {
        Self(Vec::new().into_iter().peekable())
    }
}

impl Devices {
    /// Reads them, for at most [`MAX_RECIPIENTS`].
    pub async fn read<R: Records>(
        records: &R,
        lane: Lane,
        asked: &[Asked<'_>],
        with_locale: bool,
    ) -> Result<Self, StoreError> {
        let devices = Self::read_raw(records, lane, asked, with_locale).await?;
        Ok(Self::from_sorted(devices))
    }

    async fn read_raw<R: Records>(
        records: &R,
        lane: Lane,
        asked: &[Asked<'_>],
        with_locale: bool,
    ) -> Result<Vec<(u32, Device)>, StoreError> {
        let mut devices = records.load(lane, asked, with_locale).await?;
        if !devices.is_sorted_by_key(|(position, _)| *position) {
            devices.sort_by_key(|(position, _)| *position);
        }
        Ok(devices)
    }

    fn from_sorted(devices: Vec<(u32, Device)>) -> Self {
        Self(devices.into_iter().peekable())
    }

    /// Moves those of a recipient into `devices`. Called for one recipient after the other.
    pub fn take(&mut self, position: usize, devices: &mut Vec<Device>) {
        devices.clear();
        let is_of_it = |(other, _): &(u32, Device)| *other as usize == position;
        while let Some((_, device)) = self.0.next_if(is_of_it) {
            devices.push(device);
        }
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

/// The messages with a replace key that this node has begun with. A message is in memory until its last
/// result is stored, so the tables know about those that are not here any more.
#[derive(Default)]
pub struct Begun(Mutex<Vec<Weak<Message>>>);

impl Begun {
    /// Adds messages. Returns those that a newer one with the same key replaces.
    fn add(&self, messages: &[Arc<Message>]) -> Obsolete {
        let mut begun = lock(&self.0);
        begun.extend(messages.iter().map(Arc::downgrade));
        let oldest = messages.iter().map(|message| message.id).min();
        let newer = begun.iter().filter_map(Weak::upgrade);
        let newer: Vec<_> = newer.filter(|message| Some(message.id) > oldest).collect();
        drop(begun);
        let mut asked: HashMap<_, Vec<MessageId>> = HashMap::new();
        for message in messages.iter().filter(|_| !newer.is_empty()) {
            for recipient in &message.recipients {
                let key = (message.replace_id, &recipient.user);
                asked.entry(key).or_default().push(message.id);
            }
        }
        let mut obsolete = Obsolete::new();
        for message in &newer {
            for Recipient { user, device } in &message.recipients {
                let older = asked.get(&(message.replace_id, user)).into_iter().flatten();
                let older = older.filter(|id| **id < message.id);
                let device = device.as_deref().unwrap_or_default();
                obsolete.extend(older.map(|id| (*id, user.clone(), device.into())));
            }
        }
        obsolete
    }

    /// Forgets the messages whose results are stored.
    pub fn clean_up(&self) {
        lock(&self.0).retain(|message| message.strong_count() > 0);
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        lock(&self.0).len()
    }
}

/// Activity lookup metadata for a Live Activity item in a loader batch.
#[derive(Clone, Copy)]
struct ActivityAsk<'a> {
    kind: &'a str,
    name: &'a str,
    is_start: bool,
}

/// What a loader reads for a batch of messages.
struct Reader<'a> {
    lane: Lane,
    node: NodeId,
    stop: &'a CancellationToken,
    batch: &'a [Item],
    asked: Vec<Asked<'a>>,
    /// Extra reads needed by each non-plain item's recipient range. Empty for plain batches.
    item_needs: Vec<(Range<usize>, Needs)>,
    /// Recipient ranges of items that need counter updates, paired with their index in `batch`.
    counter_items: Vec<(Range<usize>, usize)>,
    /// Live Activity items' recipient ranges and lookup keys. Empty when no Live Activity is in
    /// the batch.
    activity_items: Vec<(Range<usize>, ActivityAsk<'a>)>,
    /// The recipients of one read. It changes with the number of their devices.
    size: &'a mut usize,
    devices: Devices,
    /// Rows from `users` for the current chunk, empty when no message in the chunk needs them.
    users: HashMap<(AppName, Box<str>), UserRow>,
    /// Per-position counters for the current chunk, empty when no message in the chunk needs them.
    position_counters: HashMap<usize, UserCounters>,
    /// Live Activity tokens and channels for the current chunk, empty when unused.
    activities: Vec<ActivityToken>,
    /// Those of the current recipient.
    of_recipient: Vec<Device>,
    /// The positions of the recipients of the last read.
    read: Range<usize>,
    /// The position of the next recipient.
    next: usize,
    /// What ended or waits already, of messages that a node had before.
    handled: HandledBefore,
    /// What newer messages replace.
    obsolete: Obsolete,
    /// What the notifications of the batch replace, of apps that clear them everywhere.
    shown_now: HashSet<ReplaceId>,
    /// Whether each message looks back alone, to find the one for which that can never succeed.
    looks_back_alone: bool,
}

impl Reader<'_> {
    /// Extra reads needed for recipients in `range`.
    fn needs_for(&self, range: &Range<usize>) -> Needs {
        let mut needs = Needs::default();
        for (item_range, item_needs) in &self.item_needs {
            if item_range.start < range.end && range.start < item_range.end {
                needs.merge(*item_needs);
            }
        }
        needs
    }

    fn user_row(&self, app: &AppName, user: &str) -> Option<&UserRow> {
        if self.users.is_empty() {
            return None;
        }
        self.users.get(&(app.clone(), Box::from(user)))
    }

    /// What the notifications of this message clear on the devices of a user.
    fn clears_for(&self, message: &Message, user: &str, now: Millis) -> Option<Arc<[ReplaceId]>> {
        let row = self.user_row(&message.app, user)?;
        let is_shown_now = |id| self.shown_now.contains(&id);
        clears::of(&row.clears, message, is_shown_now, now)
    }

    /// Notes that a notification replaces one that the user has read. It is news, so the next
    /// notifications must not clear it.
    fn note_shown_again(&self, message: &Message, user: &str, ready: &mut Ready) {
        if !self.shown_now.contains(&message.replaces()) || !is_notification(message) {
            return;
        }
        let row = self.user_row(&message.app, user);
        if let Some(read_at) = row.and_then(|row| clears::read_at(&row.clears, message)) {
            let name = (
                message.app.clone(),
                user.into(),
                message.replaces(),
                read_at,
            );
            ready.shown_again.insert(name);
        }
    }

    fn position_counters(&self, position: usize) -> &UserCounters {
        if self.position_counters.is_empty() {
            return &EMPTY_COUNTERS;
        }
        self.position_counters
            .get(&position)
            .unwrap_or(&EMPTY_COUNTERS)
    }

    /// Goes on with the recipient at this position.
    fn skip_to(&mut self, position: usize) {
        self.next = position;
        self.read = position..position;
        self.devices = Devices::default();
    }

    /// Goes on with the next recipient, which was read.
    fn go_on(&mut self) {
        let position = self.next - self.read.start;
        self.devices.take(position, &mut self.of_recipient);
        self.next += 1;
    }

    /// Not for a delivery that waited. Its row is one of `handled`, but it goes on now.
    fn has(&self, item: &Item, user: &str, device: &str) -> bool {
        let name = || (item.message.id, user.into(), device.into());
        !self.handled.is_empty() && item.wait.is_none() && self.handled.contains(&name())
    }

    /// Whether a newer message with the same key replaces the message for this device.
    fn is_replaced(&self, item: &Item, recipient: &Recipient, device: Option<&Device>) -> bool {
        let has = |device: &str| {
            let name = (item.message.id, recipient.user.clone(), device.into());
            self.obsolete.contains(&name)
        };
        !self.obsolete.is_empty() && (has("") || device.is_some_and(|device| has(&device.id)))
    }

    /// Whether nothing is left to do for the current recipient.
    fn has_all(&self, item: &Item, recipient: &Recipient) -> bool {
        let devices = &self.of_recipient;
        let has = |device: &str| self.has(item, &recipient.user, device);
        let mut registered = devices.iter().filter(|device| is_registered(device));
        has(recipient.device.as_deref().unwrap_or_default())
            || devices.iter().any(|device| has(&device.id))
                && registered.all(|device| has(&device.id))
    }
}

/// Deliveries on their way to the outboxes, and results on their way to the recorder.
struct Ready {
    now: Time,
    targets: Vec<(Arc<TargetWork>, Vec<Delivery>)>,
    /// The position of the target that was used last.
    last: usize,
    notes: Vec<Note>,
    shown_again: BTreeSet<ShownAgain>,
}

impl Ready {
    fn new() -> Self {
        Self {
            now: Time::now(),
            targets: Vec::new(),
            last: 0,
            notes: Vec::new(),
            shown_again: BTreeSet::new(),
        }
    }

    /// The position of a target.
    fn find(&mut self, key: &TargetKey) -> Option<usize> {
        let is_it = |(target, _): &(Arc<TargetWork>, _)| target.key() == key;
        if !self.targets.get(self.last).is_some_and(is_it) {
            self.last = self.targets.iter().position(is_it)?;
        }
        Some(self.last)
    }

    fn state_of(
        &mut self,
        targets: &Targets,
        way: &Way<'_>,
        device: &Device,
        facts: &MessageFacts,
    ) -> TargetState {
        let now = self.now;
        if let Some(position) = self.find(&way.target) {
            let (target, _) = &self.targets[position];
            return target.state_for(device, facts, now, None);
        }
        let Some(target) = targets.open(&way.target, way.provider) else {
            return without_room(now);
        };
        let state = target.state_for(device, facts, now, None);
        self.targets.push((target, Vec::new()));
        state
    }

    /// Follows a verdict that is not an end.
    fn follow(&mut self, hub: &Hub, verdict: Verdict, key: &TargetKey, delivery: Delivery) {
        let delivery = match verdict {
            Verdict::Wait { until, reason } => {
                delivery.wait(until, reason, None, self.now, hub, &mut self.notes)
            }
            _ => Some(delivery),
        };
        let Some(delivery) = delivery else { return };
        let position = self.find(key).expect("its state was asked");
        let (target, deliveries) = &mut self.targets[position];
        deliveries.push(delivery);
        // The connections can begin with them, and the state of the target counts them from now on.
        if deliveries.len() >= target.chunk() {
            target.push(deliveries, self.now, &mut self.notes);
        }
    }

    fn hand_over(&mut self, hub: &Hub) {
        for (target, deliveries) in &mut self.targets {
            if !deliveries.is_empty() {
                target.push(deliveries, self.now, &mut self.notes);
            }
        }
        hub.inbox.add(&mut self.notes);
    }
}

impl<R: Records> Dispatcher<R> {
    /// Loads the messages of the intake: urgent, direct, or campaign lane. After `stop`, it gives
    /// back what it has.
    pub(super) async fn load_messages(&self, lane: Lane, stop: CancellationToken) {
        let queue = self.intake.queue(lane);
        let mut batch = Vec::new();
        let mut size = MAX_RECIPIENTS;
        loop {
            let added = queue.added();
            tokio::pin!(added);
            added.as_mut().enable();
            let has_room = self.hub.room.notified();
            tokio::pin!(has_room);
            has_room.as_mut().enable();
            let hold = |item: &Item| match (lane, item.campaign_provider) {
                (Lane::Campaign, Some(provider)) => {
                    self.targets
                        .holds_for_provider(&item.message.app, provider, lane)
                }
                _ => self.targets.holds(&item.message.app, item.message.lane),
            };
            queue.take(MAX_RECIPIENTS, hold, &mut batch);
            if batch.is_empty() {
                let is_held = !queue.is_empty();
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = added => {}
                    () = has_room, if is_held => {}
                    () = sleep(HOLD_TIME), if is_held => {}
                }
                continue;
            }
            let node = self.hub.lease.node();
            // The rows of the others belong to another node.
            batch.retain(|item| item.node == node);
            let span = self.hub.metrics.span("load", SpanKind::Internal);
            let done = self.load_batch(lane, node, &batch, &mut size, &stop).await;
            let messages = KeyValue::new("messages", done as i64);
            span.span().set_attribute(messages);
            drop(span);
            let rest = batch.split_off(done);
            self.give_back(rest);
            batch.clear();
        }
    }

    /// Returns the number of messages that it is done with. The others go back to the table.
    async fn load_batch(
        &self,
        lane: Lane,
        node: NodeId,
        batch: &[Item],
        size: &mut usize,
        stop: &CancellationToken,
    ) -> usize {
        let mut asked = Vec::new();
        let mut item_needs = Vec::new();
        let mut counter_items = Vec::new();
        let mut activity_items = Vec::new();
        let mut shown_now = HashSet::new();
        let mut active_counts = Vec::with_capacity(batch.len());
        for (item_index, item) in batch.iter().enumerate() {
            let start = asked.len();
            for (index, recipient) in item.message.recipients.iter().enumerate() {
                if is_skipped_position(&item.message, index, recipient) {
                    continue;
                }
                asked.push(Asked {
                    app: &item.message.app,
                    user: &recipient.user,
                    device: recipient.device.as_deref(),
                });
            }
            active_counts.push(asked.len() - start);
            let rules = self.hub.rules.of(&item.message.app);
            if rules.clear_everywhere.is_some() && is_notification(&item.message) {
                shown_now.insert(item.message.replaces());
            }
            let mut needs = self.hub.rules.needs(&item.message);
            // A device-level wait already passed user rules 4–10 and does not count again.
            if item
                .wait
                .as_ref()
                .is_some_and(|wait| wait.provider.is_some())
            {
                needs.counters = false;
            }
            if needs.any() {
                item_needs.push((start..asked.len(), needs));
            }
            if needs.counters {
                counter_items.push((start..asked.len(), item_index));
            }
            if needs.activities
                && let Some(activity) = item
                    .message
                    .content
                    .extras
                    .as_deref()
                    .and_then(|extras| extras.activity.as_ref())
            {
                activity_items.push((
                    start..asked.len(),
                    ActivityAsk {
                        kind: &activity.kind,
                        name: &activity.name,
                        is_start: activity.event == ActivityEvent::Start,
                    },
                ));
            }
        }
        let mut reader = Reader {
            lane,
            node,
            stop,
            batch,
            asked,
            item_needs,
            counter_items,
            activity_items,
            size,
            devices: Devices::default(),
            users: HashMap::new(),
            position_counters: HashMap::new(),
            activities: Vec::new(),
            of_recipient: Vec::new(),
            read: 0..0,
            next: 0,
            handled: HandledBefore::default(),
            obsolete: Obsolete::default(),
            shown_now,
            looks_back_alone: false,
        };
        match self.look_back(batch, &mut reader).await {
            Ok(()) => {}
            Err(Unanswered::GaveUp) => return 0,
            Err(Unanswered::Hopeless) => reader.looks_back_alone = true,
        }
        let mut ready = Ready::new();
        let mut done = 0;
        for (item, active) in batch.iter().zip(active_counts) {
            done += 1;
            let tracked = Tracked::new(item, item.message.is_partial, &self.hub.inbox);
            let end = reader.next + active;
            let load = self.load(item, &tracked, &mut reader, &mut ready);
            let loaded = AssertUnwindSafe(load).catch_unwind().await;
            match loaded.unwrap_or(Err(Unanswered::Hopeless)) {
                Ok(()) => tracked.loaded(&mut ready.notes),
                Err(Unanswered::GaveUp) => {
                    tracked.give_back();
                    break;
                }
                Err(Unanswered::Hopeless) => {
                    log_mistake(item.message.id);
                    tracked.put_off(item.story());
                    reader.skip_to(end);
                }
            }
        }
        ready.hand_over(&self.hub);
        if !ready.shown_again.is_empty()
            && let Err(error) = self.records.forget_clears(&ready.shown_again).await
        {
            warn!(%error, "notifications that were shown again can disappear with the next ones");
        }
        done
    }

    /// Reads what another node did with messages before, ends older ones that these replace, and finds out
    /// which of these are replaced themselves.
    async fn look_back(&self, batch: &[Item], reader: &mut Reader<'_>) -> Result<(), Unanswered> {
        // Campaign batches track completed and waiting positions in `open_messages.done` and write
        // no rows into `deliveries`, so they never query `handled_before`.
        let is_partial = |item: &&Item| {
            item.wait.is_none() && item.message.is_partial && item.message.campaign.is_none()
        };
        let partial = batch.iter().filter(is_partial);
        let partial: Vec<_> = partial.map(|item| item.message.id).collect();
        let (node, stop) = (reader.node, reader.stop);
        if !partial.is_empty() {
            let read = || self.records.handled_before(&partial);
            reader.handled.extend(self.insist(node, stop, read).await?);
        }
        let messages = batch.iter().map(|item| &item.message);
        let with_key = messages.filter(|message| message.replace_id.is_some());
        let with_key: Vec<_> = with_key.cloned().collect();
        if !with_key.is_empty() {
            // Before the tables are asked, because its results may be stored in the meantime.
            reader.obsolete.extend(self.begun.add(&with_key));
            let replace = || self.records.replace_older(&with_key);
            let obsolete = self.insist(node, stop, replace).await?;
            reader.obsolete.extend(obsolete);
        }
        Ok(())
    }

    /// Reads the recipients of a message, decides about each, and puts its deliveries on their way.
    async fn load(
        &self,
        item: &Item,
        tracked: &Arc<Tracked>,
        reader: &mut Reader<'_>,
        ready: &mut Ready,
    ) -> Result<(), Unanswered> {
        let hub = &*self.hub;
        let message = &*item.message;
        if reader.looks_back_alone {
            self.look_back(slice::from_ref(item), reader).await?;
        }
        let passed_user_rules = item
            .wait
            .as_ref()
            .is_some_and(|wait| wait.provider.is_some());
        let mut look = Look::new(
            message,
            hub.providers_of(&message.app),
            hub.rules.of(&message.app),
            passed_user_rules,
        );
        if is_grouping_wait(item) {
            look = look.after_grouping_wait();
        }
        let queue = self.intake.queue(message.lane);
        let loaded_late = queue.reason_since(&message.app, item.due_at);
        let mut history = item.history(loaded_late);
        let mut places = 0;
        // The message comes with its first deliveries, and its request is about as large.
        let mut shared_memory = 2 * message.memory();
        let mut decided = Vec::new();
        let mut postponed = Postponed::default();
        let mut loaded = Ok(());
        for (index, recipient) in message.recipients.iter().enumerate() {
            if is_skipped_position(message, index, recipient) {
                continue;
            }
            if reader.next == reader.read.end {
                match self.read_more(reader, ready).await {
                    Err(Unanswered::Hopeless) => {
                        // It waits with the message, and the others go on.
                        reader.skip_to(reader.next + 1);
                        loaded = Err(Unanswered::Hopeless);
                        continue;
                    }
                    read => read?,
                }
            }
            let position = reader.next;
            reader.go_on();
            if reader.has_all(item, recipient) {
                continue;
            }
            let devices = reader.of_recipient.iter();
            let registered = devices.filter(|device| is_registered(device));
            let needed = registered.count().max(1);
            if places < needed {
                let rest = message.recipients.len() - index;
                let free = hub.places.free(message.lane).count;
                let count = rest.min(PLACES_AT_ONCE).min(free).max(needed);
                let size = Size {
                    count,
                    bytes: count * DELIVERY_BYTES + mem::take(&mut shared_memory),
                };
                tracked.hold(self.take_places(message.lane, size, reader, ready).await?);
                places += count;
            }
            history.explain_delay(ready.now, || loaded_late);
            self.decide(
                &mut look,
                item,
                position,
                recipient,
                reader,
                ready,
                &mut decided,
            );
            // What a recipient does not need is for the next one.
            places -= decided.len();
            tracked.add(decided.len());
            if decided
                .iter()
                .any(|decided| decided.verdict == Verdict::Send)
            {
                reader.note_shown_again(message, &recipient.user, ready);
            }
            // Without the feature, a row can still have what it got before.
            let clears = look
                .clears_everywhere()
                .then(|| reader.clears_for(message, &recipient.user, ready.now.millis))
                .flatten();
            for decided in decided.drain(..) {
                let is_replaced = reader.is_replaced(item, recipient, decided.device.as_ref());
                self.put(
                    decided,
                    is_replaced,
                    recipient,
                    index as u16,
                    clears.clone(),
                    history.clone(),
                    tracked,
                    &mut postponed,
                    ready,
                );
            }
        }
        if loaded.is_ok() && !postponed.is_empty() {
            tracked.store_postponed(postponed.into_batches(&item.message), &mut ready.notes);
        }
        loaded
    }

    /// Adds the verdicts about the devices of the current recipient that nothing happened to yet.
    #[allow(clippy::too_many_arguments)]
    fn decide<'a>(
        &self,
        look: &mut Look<'a>,
        item: &Item,
        position: usize,
        recipient: &Recipient,
        reader: &mut Reader<'_>,
        ready: &mut Ready,
        decided: &mut Vec<Decided<'a>>,
    ) {
        let now = ready.now.millis;
        let state_of = |way: &Way<'_>, device: &Device, facts: &MessageFacts| {
            ready.state_of(&self.targets, way, device, facts)
        };
        let user_key =
            (!reader.users.is_empty()).then(|| (item.message.app.clone(), recipient.user.clone()));
        let user_row = user_key.as_ref().and_then(|key| reader.users.get(key));
        let counters = reader
            .position_counters
            .get(&position)
            .unwrap_or(&EMPTY_COUNTERS);
        let activities = reader.activities.as_slice();
        let devices = &mut reader.of_recipient;
        let decide = || {
            look.decide(
                recipient, devices, user_row, counters, activities, now, state_of, decided,
            );
            Ok(())
        };
        if guarded(item.message.id, decide).is_err() {
            decided.clear();
            decided.push(MISTAKE);
        }
        decided.retain(|decided| match &decided.device {
            Some(device) => !reader.has(item, &device.user, &device.id),
            None => true,
        });
    }

    /// Ends a delivery, stores it until later, or puts it into the outbox of its target.
    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        decided: Decided<'_>,
        is_replaced: bool,
        recipient: &Recipient,
        position: u16,
        clears: Option<Arc<[ReplaceId]>>,
        history: History,
        tracked: &Arc<Tracked>,
        postponed: &mut Postponed,
        ready: &mut Ready,
    ) {
        let Decided {
            verdict,
            device,
            way,
            activity_token,
            activity_kind,
        } = decided;
        let now = ready.now;
        let is_grouped = tracked
            .message
            .options
            .as_deref()
            .is_some_and(|options| options.group.is_some());
        let end = match verdict {
            Verdict::End { end, reason } => Some((end.into(), reason)),
            _ if is_replaced => Some((
                Status::Replaced,
                if is_grouped {
                    Reason::Combined
                } else {
                    Reason::ReplacedByNewer
                },
            )),
            _ => None,
        };
        if let Some(end) = end {
            let ended = end_of(history, recipient, device, end, now);
            return tracked.end(ended, &mut ready.notes);
        }
        let Some(device) = device else {
            let Verdict::Wait { until, reason } = verdict else {
                unreachable!("only a wait or an end can be about a whole user");
            };
            if tracked.message.campaign.is_some() {
                postponed.add(recipient.clone(), until, reason);
                tracked.postpone_one();
                return;
            }
            return store_user_wait(tracked, recipient, history, until, reason, ready);
        };
        let Some(way) = way else {
            return store_unreadable_wait(tracked, device, history, verdict, ready);
        };
        let delivery = Delivery {
            tracked: Arc::clone(tracked),
            device,
            prepared: way.prepared,
            clears,
            position,
            activity_token,
            activity_kind,
            history,
            queued_at: now,
            sent_at: None,
            returns: 0,
            has_new_address: false,
            lacks_access: false,
            probe: None,
        };
        ready.follow(&self.hub, verdict, &way.target, delivery);
    }

    /// Reads the devices of the next recipients, plus optional per-user tables only when a message
    /// in the chunk needs them. When a read can never succeed, it reads fewer and fewer until only
    /// the recipient that is the cause is left.
    async fn read_more(
        &self,
        reader: &mut Reader<'_>,
        ready: &mut Ready,
    ) -> Result<(), Unanswered> {
        // It can take a while.
        ready.hand_over(&self.hub);
        let begin = reader.read.end;
        let mut count = (reader.asked.len() - begin).min(*reader.size);
        let (raw_devices, chunk_needs) = loop {
            let range = begin..begin + count;
            let chunk_needs = reader.needs_for(&range);
            let asked = &reader.asked[range];
            let read = || {
                Devices::read_raw(
                    &self.records,
                    reader.lane,
                    asked,
                    chunk_needs.zone_and_language,
                )
            };
            match self.insist(reader.node, reader.stop, read).await {
                Ok(devices) => break (devices, chunk_needs),
                Err(Unanswered::Hopeless) if count > 1 => count /= 2,
                Err(unanswered) => {
                    // The next ones can have the same problem.
                    *reader.size = 1;
                    return Err(unanswered);
                }
            }
        };
        let range = begin..begin + count;
        if chunk_needs.users {
            let asked = &reader.asked[range.clone()];
            let mut users: Vec<(&AppName, &str)> =
                asked.iter().map(|asked| (asked.app, asked.user)).collect();
            users.sort_unstable();
            users.dedup();
            let read = || self.records.load_users(reader.lane, &users);
            reader.users = self.insist(reader.node, reader.stop, read).await?;
        } else if !reader.users.is_empty() {
            reader.users.clear();
        }
        if chunk_needs.activities {
            let mut asked_activities = Vec::new();
            for (item_range, ask) in &reader.activity_items {
                let lo = range.start.max(item_range.start);
                let hi = range.end.min(item_range.end);
                for asked in &reader.asked[lo..hi] {
                    asked_activities.push(AskedActivity {
                        app: asked.app,
                        user: asked.user,
                        device: asked.device,
                        kind: if asked.user.is_empty() { "" } else { ask.kind },
                        name: if ask.is_start && !asked.user.is_empty() {
                            ""
                        } else {
                            ask.name
                        },
                    });
                }
            }
            let read = || self.records.load_activities(reader.lane, &asked_activities);
            reader.activities = self.insist(reader.node, reader.stop, read).await?;
        } else if !reader.activities.is_empty() {
            reader.activities.clear();
        }
        ready.now = Time::now();
        if chunk_needs.counters {
            self.count_chunk_counters(reader, &range, &raw_devices, ready.now.millis)
                .await?;
        } else if !reader.position_counters.is_empty() {
            reader.position_counters.clear();
        }
        reader.read = range;
        reader.devices = Devices::from_sorted(raw_devices);
        let devices = reader.devices.len().max(1);
        *reader.size = (count * MAX_DEVICES / devices).clamp(1, MAX_RECIPIENTS);
        Ok(())
    }

    /// Runs the two batched counter passes for a chunk that uses grouping or frequency limits:
    /// 1. Pass 1 (`group:*`): only for recipients that passed Rules 1–8.
    /// 2. Pass 2 (`limit:*`): only for recipients that passed Rules 1–9 and were not replaced.
    ///
    /// Within one batch, multiple distinct messages for the same user are incremented in one
    /// statement and reconstructed into sequential per-message counts (`start_count + k`), while
    /// identical sources (such as 3 devices of one user in a campaign) count once.
    async fn count_chunk_counters(
        &self,
        reader: &mut Reader<'_>,
        range: &Range<usize>,
        raw_devices: &[(u32, Device)],
        now: Millis,
    ) -> Result<(), Unanswered> {
        reader.position_counters.clear();

        // Build per-position device slices in O(raw_devices.len()).
        let chunk_len = range.len();
        let mut device_ranges: Vec<Range<usize>> = vec![0..0; chunk_len];
        let mut cursor = 0;
        for (rel_pos, slot) in device_ranges.iter_mut().enumerate() {
            let start = cursor;
            while cursor < raw_devices.len() && raw_devices[cursor].0 as usize == rel_pos {
                cursor += 1;
            }
            *slot = start..cursor;
        }

        // Step A: Find all recipients in this chunk that pass Rules 1–8.
        struct Eligible {
            position: usize,
            item_index: usize,
            was_grouping_wait: bool,
            is_replaced: bool,
        }
        let mut eligible = Vec::new();
        let mut buf = Vec::new();
        for (item_range, item_index) in &reader.counter_items {
            let lo = range.start.max(item_range.start);
            let hi = range.end.min(item_range.end);
            if lo >= hi {
                continue;
            }
            let item = &reader.batch[*item_index];
            let message = &*item.message;
            let is_app_known = self.hub.providers_of(&message.app).is_some();
            let msg_facts = facts_of(message, is_app_known);
            if decide_message(&msg_facts, now) != Verdict::Send {
                continue;
            }
            let app_rules = self.hub.rules.of(&message.app);
            let was_grouping = is_grouping_wait(item);
            for pos in lo..hi {
                let asked = &reader.asked[pos];
                let dev_range = &device_ranges[pos - range.start];
                buf.clear();
                buf.extend(
                    raw_devices[dev_range.clone()]
                        .iter()
                        .map(|(_, d)| d.clone()),
                );
                if has_all_devices(reader, item, asked.user, asked.device, &buf) {
                    continue;
                }
                let user_row = reader.user_row(&message.app, asked.user);
                let pre_facts = app_rules.facts(
                    message,
                    &buf,
                    asked.device,
                    user_row,
                    &EMPTY_COUNTERS,
                    false,
                    true,
                    now,
                );
                if decide_user(&msg_facts, &pre_facts, now) != Verdict::Send {
                    continue;
                }
                let is_replaced = !reader.obsolete.is_empty()
                    && (reader.obsolete.contains(&(
                        message.id,
                        Box::from(asked.user),
                        Box::from(""),
                    )) || asked.device.is_some_and(|dev| {
                        reader.obsolete.contains(&(
                            message.id,
                            Box::from(asked.user),
                            Box::from(dev),
                        ))
                    }));
                eligible.push(Eligible {
                    position: pos,
                    item_index: *item_index,
                    was_grouping_wait: was_grouping,
                    is_replaced,
                });
            }
        }
        if eligible.is_empty() {
            return Ok(());
        }

        // Step B: Pass 1 — Grouping (`group:*`).
        let mut group_entries = Vec::new();
        for entry in &eligible {
            let item = &reader.batch[entry.item_index];
            let message = &*item.message;
            let app_rules = self.hub.rules.of(&message.app);
            let (Some(config), Some(group)) = (
                app_rules.grouping.as_ref(),
                message.options.as_deref().and_then(|o| o.group.as_deref()),
            ) else {
                continue;
            };
            let asked = &reader.asked[entry.position];
            group_entries.push(CounterEntry {
                position: entry.position,
                app: message.app.clone(),
                user: Box::from(asked.user),
                name: grouping::counter_name(group),
                period_ms: crate::model::millis(config.window),
                add: if entry.was_grouping_wait { 0 } else { 1 },
                source: Some(message.id.0),
            });
        }
        if !group_entries.is_empty() {
            self.run_counter_pass(reader, &group_entries, now).await?;
        }

        // Step C: Pass 2 — Frequency limits (`limit:*`), only for recipients passing Rule 9 and
        // not already replaced.
        let mut limit_entries = Vec::new();
        for entry in &eligible {
            if entry.is_replaced {
                continue;
            }
            let item = &reader.batch[entry.item_index];
            let message = &*item.message;
            if message.urgency == Urgency::Urgent {
                continue;
            }
            let app_rules = self.hub.rules.of(&message.app);
            if app_rules.limits.is_empty() {
                continue;
            }
            // Skip recipients that will wait at Rule 9 (`grouping`).
            let pos_counters = reader.position_counters(entry.position);
            if grouping::ask(
                message,
                app_rules.grouping.as_ref(),
                pos_counters,
                entry.was_grouping_wait,
                now,
            )
            .is_some()
            {
                continue;
            }
            let asked = &reader.asked[entry.position];
            let source = Some(message.campaign.map_or(message.id.0, |c| c.id.0));
            for limit in limits::matching_limits(message, &app_rules.limits) {
                limit_entries.push(CounterEntry {
                    position: entry.position,
                    app: message.app.clone(),
                    user: Box::from(asked.user),
                    name: limits::counter_name(limit),
                    period_ms: limits::period_ms(limit.per),
                    add: 1,
                    source,
                });
            }
        }
        if !limit_entries.is_empty() {
            self.run_counter_pass(reader, &limit_entries, now).await?;
        }
        Ok(())
    }

    /// Executes one batched `count_users` call for `entries` and populates
    /// `reader.position_counters` with each entry's sequential post-increment counter.
    async fn run_counter_pass(
        &self,
        reader: &mut Reader<'_>,
        entries: &[CounterEntry],
        now: Millis,
    ) -> Result<(), Unanswered> {
        type CounterKey = (AppName, Box<str>, Box<str>);
        let mut asks = Vec::with_capacity(entries.len());
        // Track distinct non-zero sources per `(app, user, name)` in arrival order so multiple
        // messages for one user in one batch receive `start_count + 1..=end_count`.
        let mut key_sources: HashMap<CounterKey, Vec<Option<[u8; 16]>>> = HashMap::new();
        let mut entry_order: Vec<Option<usize>> = Vec::with_capacity(entries.len());

        for entry in entries {
            let key = (entry.app.clone(), entry.user.clone(), entry.name.clone());
            if entry.add == 0 {
                entry_order.push(None);
                asks.push(CounterAsk {
                    app: entry.app.clone(),
                    user: entry.user.clone(),
                    name: entry.name.clone(),
                    period_ms: entry.period_ms,
                    add: 0,
                    source: entry.source,
                });
                continue;
            }
            let sources = key_sources.entry(key).or_default();
            let existing = entry
                .source
                .and_then(|src| sources.iter().position(|other| *other == Some(src)));
            let order = match existing {
                Some(idx) => idx,
                None => {
                    let idx = sources.len();
                    sources.push(entry.source);
                    asks.push(CounterAsk {
                        app: entry.app.clone(),
                        user: entry.user.clone(),
                        name: entry.name.clone(),
                        period_ms: entry.period_ms,
                        add: entry.add,
                        source: entry.source,
                    });
                    idx
                }
            };
            entry_order.push(Some(order));
        }

        let call = || self.records.count_users(reader.lane, &asks, now);
        let returned = self.insist(reader.node, reader.stop, call).await?;

        for (entry, order) in entries.iter().zip(entry_order) {
            let key = (entry.app.clone(), entry.user.clone(), entry.name.clone());
            let Some(&end_counter) = returned.get(&key) else {
                continue;
            };
            let counter = match order {
                None => end_counter,
                Some(idx) => {
                    let total = key_sources.get(&key).map_or(1, Vec::len);
                    if total <= 1 {
                        end_counter
                    } else {
                        let start_count = end_counter.count.saturating_sub(total as u32);
                        Counter {
                            window_start: end_counter.window_start,
                            count: start_count.saturating_add(idx as u32 + 1),
                            last_source: entry.source,
                        }
                    }
                }
            };
            reader
                .position_counters
                .entry(entry.position)
                .or_default()
                .insert(entry.name.clone(), counter);
        }
        Ok(())
    }

    /// Memory for deliveries. While there is none, others can only get it back when those that are
    /// ready go out.
    async fn take_places(
        &self,
        lane: Lane,
        size: Size,
        reader: &Reader<'_>,
        ready: &mut Ready,
    ) -> Result<Portion, Unanswered> {
        let places = &self.hub.places;
        if let Some(portion) = places.try_take(lane, size) {
            return Ok(portion);
        }
        ready.hand_over(&self.hub);
        let portion = tokio::select! {
            portion = places.take(lane, size) => portion,
            () = reader.stop.cancelled() => return Err(Unanswered::GaveUp),
            () = self.hub.lease.lost(reader.node) => return Err(Unanswered::GaveUp),
        };
        ready.now = Time::now();
        Ok(portion)
    }

    /// Goes on with a delivery whose device has another address by now.
    pub(super) fn send_to_new_address(
        &self,
        mut delivery: Delivery,
        device: Device,
        notes: &mut Vec<Note>,
    ) {
        let message = Arc::clone(&delivery.tracked.message);
        let mut look = Look::new(
            &message,
            self.hub.providers_of(&message.app),
            self.hub.rules.of(&message.app),
            true,
        );
        let mut ready = Ready::new();
        let now = ready.now;
        let state_of = |way: &Way<'_>, device: &Device, facts: &MessageFacts| {
            ready.state_of(&self.targets, way, device, facts)
        };
        let decided = look.decide_device(device, &[], None, now.millis, state_of);
        delivery.device = decided.device.expect("it was decided about");
        if let Verdict::End { end, reason } = decided.verdict {
            return delivery.stop(end, reason, None, now, notes);
        }
        if let Some(way) = decided.way {
            delivery.prepared = way.prepared;
            delivery.queued_at = now;
            ready.follow(&self.hub, decided.verdict, &way.target, delivery);
        } else {
            let Delivery {
                tracked,
                device,
                history,
                ..
            } = delivery;
            store_unreadable_wait(&tracked, device, history, decided.verdict, &mut ready);
        }
        ready.hand_over(&self.hub);
    }
}

/// One counter update request bound to its recipient position in the current loader chunk.
struct CounterEntry {
    position: usize,
    app: AppName,
    user: Box<str>,
    name: Box<str>,
    period_ms: Millis,
    add: u32,
    source: Option<[u8; 16]>,
}

/// Whether a message shows something that can be cleared. A Live Activity ends in its own way.
fn is_notification(message: &Message) -> bool {
    let extras = message.content.extras.as_deref();
    extras.is_none_or(|extras| !extras.is_silent && extras.activity.is_none())
}

/// Whether `item` is a whole-user wait resuming after a `Reason::Grouping` window ended.
fn is_grouping_wait(item: &Item) -> bool {
    item.wait.as_ref().is_some_and(|wait| {
        wait.provider.is_none()
            && wait
                .story
                .entries()
                .iter()
                .any(|entry| entry.reason == Some(Reason::Grouping.into()))
    })
}

/// Equivalent of [`Reader::has_all`] operating on an explicit device slice during counter pre-checks.
fn has_all_devices(
    reader: &Reader<'_>,
    item: &Item,
    user: &str,
    asked_device: Option<&str>,
    devices: &[Device],
) -> bool {
    if reader.handled.is_empty() || item.wait.is_some() {
        return false;
    }
    let has = |device: &str| reader.has(item, user, device);
    let mut registered = devices.iter().filter(|device| is_registered(device));
    has(asked_device.unwrap_or_default())
        || devices.iter().any(|device| has(&device.id)) && registered.all(|device| has(&device.id))
}

/// Whether a recipient slot of a campaign batch is already finished/waiting (`done`) or erased
/// (`["",""]`).
fn is_skipped_position(message: &Message, index: usize, recipient: &Recipient) -> bool {
    message.campaign.is_some()
        && (recipient.user.is_empty()
            || u16::try_from(index).is_ok_and(|pos| message.done.contains(pos)))
}

/// About a recipient as a whole, because nobody knows which of its devices the panic was about.
const MISTAKE: Decided<'static> = Decided {
    verdict: Verdict::End {
        end: End::Failed,
        reason: Reason::InternalError,
    },
    device: None,
    way: None,
    activity_token: None,
    activity_kind: None,
};

/// Stores a whole-user wait (`device` empty unless a specific device was named, `provider: None`)
/// and keeps the wait entry in `history.story`.
fn store_user_wait(
    tracked: &Tracked,
    recipient: &Recipient,
    mut history: History,
    until: Millis,
    reason: Reason,
    ready: &mut Ready,
) {
    history
        .story
        .push(Entry::waiting(ready.now.millis, reason, Some(until)));
    let wait = NewWait {
        message: Arc::clone(&tracked.message),
        user: recipient.user.clone(),
        device: recipient.device.clone().unwrap_or_default(),
        provider: None,
        due_at: until,
        reason,
        tries: history.tries,
        story: history.story,
        was_waiting: tracked.was_waiting(),
    };
    tracked.store_wait(wait, None, &mut ready.notes);
}

/// Stores a delivery to a device that this version cannot read. Its story says that only once.
fn store_unreadable_wait(
    tracked: &Tracked,
    device: Device,
    mut history: History,
    verdict: Verdict,
    ready: &mut Ready,
) {
    let Verdict::Wait { until, reason } = verdict else {
        unreachable!("nothing is sent without a way");
    };
    let entry = Entry::waiting(ready.now.millis, reason, None);
    let last = history.story.entries().last();
    if last.is_none_or(|last| last.reason != entry.reason) {
        history.story.push(entry);
    }
    let wait = NewWait {
        message: Arc::clone(&tracked.message),
        user: device.user,
        device: device.id,
        provider: None,
        due_at: until,
        reason,
        tries: history.tries,
        story: history.story,
        was_waiting: tracked.was_waiting(),
    };
    tracked.store_wait(wait, None, &mut ready.notes);
}

/// The end of a delivery that never went out.
fn end_of(
    history: History,
    recipient: &Recipient,
    device: Option<Device>,
    (status, reason): (Status, Reason),
    now: Time,
) -> Ended {
    let provider = device.as_ref().and_then(Device::provider);
    let device = device.map(|device| device.id);
    let device = device.or_else(|| recipient.device.clone());
    Ended {
        user: recipient.user.clone(),
        device: device.unwrap_or_default(),
        provider,
        status,
        reason: Some(reason),
        tries: history.tries,
        finished_at: now.millis,
        took: None,
        provider_id: None,
        story: history.story,
    }
}

/// The state of a target that cannot be opened, because there are too many.
fn without_room(now: Time) -> TargetState {
    TargetState {
        paused: Some((after(now, ROOM_WAIT), Reason::ProviderBusy)),
    }
}
