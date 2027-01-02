//! A store in memory with the rules of the real one. It counts the calls, and each of them can fail or
//! hang.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use allocation_counter::opt_out;
use tokio::{sync::watch, time::timeout};

use crate::{
    dispatch::{Records, clock::Time},
    message::{Address, Content, Device, Ended, Message, Recipient},
    model::{
        AppName, CampaignId, Lane, MessageId, Millis, NodeId, ProviderKind, ReplaceId, Status,
    },
    reason::Reason,
    store::{
        ActivityToken, Alert, Asked, AskedActivity, Counter, CounterAsk, DueWait,
        GoneActivityToken, GoneDevice, GoneOutcome, HandledBefore, Held, Lease, LoadedCounters,
        LoadedUsers, NewWait, NextDue, Obsolete, Partial, Recorded, Results, ShownAgain,
        StoreError, Stuck, UserRow,
    },
    story::{Entry, Story},
    testing::ended,
};

/// Before a call is repeated.
const PAUSE: Duration = Duration::from_millis(50);

pub const BAD_USER: &str = "bad";

/// Message, user and device.
pub type Name = (MessageId, Box<str>, Box<str>);

#[derive(Clone)]
pub struct FakeRecords {
    lease: Lease,
    tables: Arc<Mutex<Tables>>,
    /// Calls that hang.
    held: watch::Sender<BTreeSet<&'static str>>,
}

#[derive(Default)]
pub struct Tables {
    pub devices: BTreeMap<(Box<str>, Box<str>), Device>,
    /// When devices registered, if that matters.
    pub registered: BTreeMap<(Box<str>, Box<str>), Millis>,
    pub users: BTreeMap<(AppName, Box<str>), UserRow>,
    pub activities: Vec<ActivityToken>,
    pub counters: BTreeMap<(AppName, Box<str>, Box<str>), Counter>,
    pub open: BTreeMap<MessageId, OpenMessage>,
    pub waiting: BTreeMap<Name, WaitingRow>,
    pub deliveries: BTreeMap<Name, Ended>,
    /// Aggregated counts recorded for campaign batches (no rows in `deliveries` or `finished`).
    pub campaign_counts: BTreeMap<(CampaignId, Status, Option<Reason>), u64>,
    /// The time when each message finished, and its story.
    pub finished: BTreeMap<MessageId, (Millis, Story)>,
    /// The replace keys of all messages that have one.
    pub replace_ids: BTreeMap<MessageId, ReplaceId>,
    pub alerts: Vec<Alert>,
    pub events: usize,
    pub calls: BTreeMap<&'static str, usize>,
    /// See [`FakeRecords::trap`].
    traps: BTreeMap<&'static str, Trap>,
    /// The next answers of calls that fail.
    failures: HashMap<&'static str, (usize, Failure)>,
}

#[derive(Clone, Copy)]
pub enum Failure {
    /// Nothing is stored.
    NotStored,
    /// The answer is lost, and nobody knows whether all is stored or nothing. Only for calls that find
    /// it out.
    Unconfirmed { is_stored: bool },
}

/// What a call does each time that it gets the same data.
#[derive(Clone, Copy, Debug)]
pub enum Trap {
    /// As a mistake in the code would.
    Panics,
    /// As a value that the database does not take would.
    IsRefused,
    /// The database takes too long, except when the call is only for this data.
    IsTooSlow,
}

pub struct OpenMessage {
    pub message: Arc<Message>,
    pub lease: Option<NodeId>,
    /// `None` while only deliveries in the other table wait.
    pub due_at: Option<Millis>,
    pub story: Story,
}

#[derive(Clone)]
pub struct WaitingRow {
    pub lease: Option<NodeId>,
    pub provider: Option<ProviderKind>,
    pub due_at: Millis,
    pub reason: Reason,
    pub tries: u32,
    pub story: Story,
}

impl FakeRecords {
    pub fn new(lease: Lease) -> Self {
        Self {
            lease,
            tables: Arc::default(),
            held: watch::Sender::default(),
        }
    }

    pub fn tables(&self) -> MutexGuard<'_, Tables> {
        self.tables.lock().expect("no panic while locked")
    }

    /// Lets the next calls with this name fail.
    pub fn fail(&self, call: &'static str, times: usize, failure: Failure) {
        self.tables().failures.insert(call, (times, failure));
    }

    /// Lets a call fail whenever it is about [`BAD_USER`], or about an alert for Apple.
    pub fn trap(&self, call: &'static str, trap: Trap) {
        self.tables().traps.insert(call, trap);
    }

    fn check_trap(&self, call: &str, is_in_it: bool, count: usize) -> Result<(), StoreError> {
        let trap = self.tables().traps.get(call).copied();
        match trap.filter(|_| is_in_it) {
            None => Ok(()),
            Some(Trap::Panics) => panic!("{call}"),
            Some(Trap::IsRefused) => Err(StoreError::Refused(Arc::new(sqlx::Error::RowNotFound))),
            Some(Trap::IsTooSlow) if count > 1 => Err(StoreError::TooSlow),
            Some(Trap::IsTooSlow) => Ok(()),
        }
    }

    /// Lets no call fail any more.
    pub fn stop_failing(&self) {
        self.tables().failures.clear();
    }

    pub fn hold(&self, call: &'static str) {
        self.held.send_modify(|held| {
            held.insert(call);
        });
    }

    pub fn let_go(&self, call: &'static str) {
        self.held.send_modify(|held| {
            held.remove(call);
        });
    }

    /// What the API does before the dispatcher gets a message, with the node that has room or why it
    /// waits.
    pub fn accept(&self, message: &Arc<Message>, room: Result<NodeId, Reason>) {
        let mut story = Story::default();
        if let Err(reason) = room {
            story.push(Entry::waiting(message.id.created_at(), reason, None));
        }
        let row = OpenMessage {
            message: Arc::clone(message),
            lease: room.ok(),
            due_at: Some(message.id.created_at()),
            story,
        };
        let mut tables = self.tables();
        let replace_id = message
            .replace_id
            .map(|replace_id| (message.id, replace_id));
        tables.replace_ids.extend(replace_id);
        assert!(tables.open.insert(message.id, row).is_none());
    }

    /// A message like this one waits, and its first recipient has a result already.
    pub fn accept_partial(&self, message: &Arc<Message>) {
        self.accept(message, Err(Reason::ServerBusy));
        let user = &message.recipients[0].user;
        let ended = ended(user, "phone", Status::Accepted, None);
        self.tables().end(message.id, &ended);
    }

    /// Frees the rows of a node that lost its lease, as another node does.
    pub fn free_rows_of(&self, node: NodeId) {
        let now = Time::now().millis;
        let entry = Entry::waiting(now, Reason::NodeStopped, None);
        let mut tables = self.tables();
        let is_of_node = |lease: Option<NodeId>| lease == Some(node);
        for open in tables
            .open
            .values_mut()
            .filter(|open| is_of_node(open.lease))
        {
            open.lease = None;
            open.due_at = Some(now);
            open.story.push(entry.clone());
        }
        for row in tables
            .waiting
            .values_mut()
            .filter(|row| is_of_node(row.lease))
        {
            row.lease = None;
            row.due_at = now;
            row.story.push(entry.clone());
        }
    }

    pub fn calls(&self, call: &str) -> usize {
        self.tables().calls.get(call).copied().unwrap_or_default()
    }

    /// Repeats a call like the store does: until it succeeds or `node` lost its lease. After a lost
    /// answer, it finds out whether the work is stored.
    async fn insist<T: Clone>(
        &self,
        name: &'static str,
        node: NodeId,
        work: impl Fn(&mut Tables, Millis) -> T,
    ) -> Option<T> {
        let mut stored = None;
        while self.lease.node() == node {
            let attempt = |tables: &mut Tables, now| {
                let output = stored.get_or_insert_with(|| work(tables, now));
                output.clone()
            };
            if let Ok(output) = self.call(name, attempt).await {
                return Some(output);
            }
            let _ = timeout(PAUSE, self.lease.lost(node)).await;
        }
        None
    }

    async fn call<T>(
        &self,
        name: &'static str,
        work: impl FnOnce(&mut Tables, Millis) -> T,
    ) -> Result<T, StoreError> {
        let mut held = self.held.subscribe();
        let _ = held.wait_for(|held| !held.contains(name)).await;
        drop(held);
        // The time of a round trip, so that others get a turn.
        tokio::task::yield_now().await;
        let mut tables = self.tables();
        *tables.calls.entry(name).or_default() += 1;
        let failure = tables
            .failures
            .get_mut(name)
            .filter(|(times, _)| *times > 0);
        let failure = failure.map(|(times, failure)| {
            *times -= 1;
            *failure
        });
        let error = || Arc::new(sqlx::Error::PoolTimedOut);
        match failure {
            Some(Failure::NotStored) => return Err(StoreError::Database(error())),
            Some(Failure::Unconfirmed { is_stored: false }) => {
                return Err(StoreError::Unconfirmed(error()));
            }
            _ => {}
        }
        let mut result = None;
        // The tests of costs do not count what a store needs.
        opt_out(|| result = Some(work(&mut tables, Time::now().millis)));
        let result = result.expect("it ran");
        match failure {
            Some(_) => Err(StoreError::Unconfirmed(error())),
            None => Ok(result),
        }
    }
}

impl Tables {
    /// The message as a node reads it from its row.
    fn read(&self, id: MessageId, recipients: Option<Vec<Recipient>>) -> Message {
        let row = &self.open[&id];
        let message = &row.message;
        let Content {
            title,
            subtitle,
            text,
            data,
            link,
            extras,
        } = &message.content;
        Message {
            id,
            app: message.app.clone(),
            lane: message.lane,
            urgency: message.urgency,
            category: message.category.clone(),
            replace_id: message.replace_id,
            expires_at: message.expires_at,
            recipients: recipients.unwrap_or_else(|| message.recipients.clone()),
            content: Content {
                title: title.clone(),
                subtitle: subtitle.clone(),
                text: text.clone(),
                data: data.clone(),
                link: link.clone(),
                extras: extras.clone(),
            },
            campaign: message.campaign,
            options: message.options.clone(),
            done: message.done.clone(),
            is_partial: self
                .deliveries
                .keys()
                .chain(self.waiting.keys())
                .any(|(other, ..)| *other == id),
            story: row.story.clone(),
            traceparent: None,
        }
    }

    fn end(&mut self, id: MessageId, ended: &Ended) {
        let name = (id, ended.user.clone(), ended.device.clone());
        assert!(!self.waiting.contains_key(&name), "{name:?} still waits");
        let previous = self.deliveries.insert(name, ended.clone());
        assert!(previous.is_none(), "{previous:?} ended twice");
    }

    fn end_parts(&mut self, partial: &Partial) {
        let id = partial.message.id;
        if partial.were_waiting {
            for recipient in &partial.message.recipients {
                let device = recipient.device.clone().unwrap_or_default();
                let name = (id, recipient.user.clone(), device);
                assert!(self.waiting.remove(&name).is_some(), "{name:?} is no row");
            }
        }
        if let Some(campaign) = partial.message.campaign {
            for ended in &partial.deliveries {
                *self
                    .campaign_counts
                    .entry((campaign.id, ended.status, ended.reason))
                    .or_default() += 1;
            }
        } else {
            for ended in &partial.deliveries {
                self.end(id, ended);
            }
        }
        if partial.gives_up_lease {
            let open = self.open.get_mut(&id).expect("the lease was checked");
            open.lease = None;
            open.due_at = None;
        }
    }

    fn store_wait(&mut self, wait: &NewWait) {
        let name = (wait.message.id, wait.user.clone(), wait.device.clone());
        assert!(!self.deliveries.contains_key(&name), "{name:?} has ended");
        let row = WaitingRow {
            lease: None,
            provider: wait.provider,
            due_at: wait.due_at,
            reason: wait.reason,
            tries: wait.tries,
            story: wait.story.clone(),
        };
        let previous = self.waiting.insert(name, row);
        assert_eq!(previous.is_some(), wait.was_waiting);
    }

    /// What has ended or waits of the messages with this key, without what was replaced.
    fn with_key(&self, key: ReplaceId) -> Vec<Name> {
        let ended = self.deliveries.iter();
        let ended = ended.filter(|(_, ended)| ended.status != Status::Replaced);
        let all = ended.map(|(name, _)| name).chain(self.waiting.keys());
        let has_it = |(id, ..): &&Name| self.replace_ids.get(id) == Some(&key);
        all.filter(has_it).cloned().collect()
    }

    /// Ends a delivery that waits, if no node has it, because there is a newer one.
    fn replace_free_wait(&mut self, name: &Name, now: Millis) {
        let row = self.waiting.get(name);
        let Some(row) = row.filter(|row| row.lease.is_none()).cloned() else {
            return;
        };
        self.waiting.remove(name);
        let (id, user, device) = name;
        let reason = Some(if row.reason == Reason::Grouping {
            Reason::Combined
        } else {
            Reason::ReplacedByNewer
        });
        let ended = Ended {
            tries: row.tries,
            finished_at: now,
            story: row.story,
            ..ended(user, device, Status::Replaced, reason)
        };
        self.end(*id, &ended);
        self.finish_if_over(*id, now);
    }

    /// Finishes a message of which nothing waits and nobody has anything.
    fn finish_if_over(&mut self, id: MessageId, now: Millis) {
        let mut rows = self.waiting.range((id, "".into(), "".into())..);
        let waits = rows.next().is_some_and(|((other, ..), _)| *other == id);
        let is_over = |open: &OpenMessage| open.lease.is_none() && open.due_at.is_none();
        if !waits && self.open.get(&id).is_some_and(is_over) {
            let open = self.open.remove(&id).expect("it was there");
            if open.message.campaign.is_none() {
                self.finished.insert(id, (now, open.story));
            }
        }
    }

    fn holds(&self, id: MessageId, node: NodeId) -> bool {
        self.open
            .get(&id)
            .is_some_and(|open| open.lease == Some(node))
    }

    fn holds_row(&self, id: MessageId, user: &str, device: &str, node: NodeId) -> bool {
        let row = self.waiting.get(&(id, user.into(), device.into()));
        row.is_some_and(|row| row.lease == Some(node))
    }

    fn is_in(lane: Lane, message: &Message) -> bool {
        message.lane == lane
    }

    fn due_messages(&self, lane: Lane) -> Vec<(Millis, MessageId)> {
        let free = self.open.values().filter(|open| open.lease.is_none());
        let free = free.filter(|open| Self::is_in(lane, &open.message));
        let mut due: Vec<_> = free
            .filter_map(|open| Some((open.due_at?, open.message.id)))
            .collect();
        due.sort_unstable();
        due
    }

    fn due_waiting(&self, lane: Lane) -> Vec<(Millis, Name)> {
        let free = self.waiting.iter().filter(|(_, row)| row.lease.is_none());
        let free = free.filter(|((id, ..), _)| Self::is_in(lane, &self.open[id].message));
        let mut due: Vec<_> = free.map(|(name, row)| (row.due_at, name.clone())).collect();
        due.sort_unstable();
        due
    }
}

fn is_to_bad_user(messages: &[Arc<Message>]) -> bool {
    let mut recipients = messages.iter().flat_map(|message| &message.recipients);
    recipients.any(|recipient| &*recipient.user == BAD_USER)
}

impl Records for FakeRecords {
    fn lease(&self) -> &Lease {
        &self.lease
    }

    async fn load(
        &self,
        lane: Lane,
        asked: &[Asked<'_>],
        with_locale: bool,
    ) -> Result<Vec<(u32, Device)>, StoreError> {
        let name = match lane {
            Lane::Urgent => "load urgent",
            Lane::Direct | Lane::Campaign => "load",
        };
        let is_in_it = asked.iter().any(|asked| asked.user == BAD_USER);
        self.check_trap(name, is_in_it, asked.len())?;
        let read = |tables: &mut Tables, _| {
            assert!(asked.len() <= 1_000);
            let positions = (0_u32..).zip(asked);
            let found = positions.flat_map(|(position, asked)| {
                let devices = tables.devices.range((asked.user.into(), "".into())..);
                let of_user = devices.take_while(|((user, _), _)| **user == *asked.user);
                let asked = of_user
                    .filter(|((_, device), _)| asked.device.is_none_or(|asked| **device == *asked));
                asked.map(move |(_, device)| {
                    let mut device = device.clone();
                    if !with_locale {
                        device.language = None;
                        device.time_zone = None;
                    }
                    (position, device)
                })
            });
            found.collect()
        };
        self.call(name, read).await
    }

    async fn load_users(
        &self,
        _lane: Lane,
        asked: &[(&AppName, &str)],
    ) -> Result<LoadedUsers, StoreError> {
        let read = |tables: &mut Tables, _| {
            let mut found = HashMap::new();
            for &(app, user) in asked {
                let key = (app.clone(), Box::from(user));
                if let Some(row) = tables.users.get(&key) {
                    found.insert(key, row.clone());
                }
            }
            found
        };
        self.call("load_users", read).await
    }

    async fn forget_clears(&self, shown: &BTreeSet<ShownAgain>) -> Result<(), StoreError> {
        let forget = |tables: &mut Tables, _| {
            for (app, user, id, read_at) in shown {
                if let Some(row) = tables.users.get_mut(&(app.clone(), user.clone())) {
                    row.clears.retain(|clear| *clear != (*id, *read_at));
                }
            }
        };
        self.call("forget_clears", forget).await
    }

    async fn load_activities(
        &self,
        _lane: Lane,
        asked: &[AskedActivity<'_>],
    ) -> Result<Vec<ActivityToken>, StoreError> {
        let read = |tables: &mut Tables, _| {
            tables
                .activities
                .iter()
                .filter(|token| {
                    asked.iter().any(|asked| {
                        token.app == *asked.app
                            && &*token.user == asked.user
                            && asked.device.is_none_or(|device| &*token.device == device)
                            && (asked.kind.is_empty() || &*token.kind == asked.kind)
                            && &*token.name == asked.name
                    })
                })
                .cloned()
                .collect()
        };
        self.call("load_activities", read).await
    }

    async fn count_users(
        &self,
        _lane: Lane,
        asks: &[CounterAsk],
        now: Millis,
    ) -> Result<LoadedCounters, StoreError> {
        let update = |tables: &mut Tables, _| {
            type CounterKey = (AppName, Box<str>, Box<str>);
            let mut found = HashMap::new();
            let mut seen_sources: HashMap<CounterKey, Vec<[u8; 16]>> = HashMap::new();
            for ask in asks {
                let key = (ask.app.clone(), ask.user.clone(), ask.name.clone());
                let current = tables.counters.get(&key).copied();
                let next = if ask.add == 0 {
                    Counter::roll(current, ask.period_ms, ask.source, now)
                } else {
                    if let Some(source) = ask.source {
                        let list = seen_sources.entry(key.clone()).or_default();
                        if list.contains(&source) {
                            if let Some(existing) = current {
                                found.insert(key, existing);
                            }
                            continue;
                        }
                        list.push(source);
                    }
                    Counter::after(current, ask.period_ms, ask.add, ask.source, now)
                };
                tables.counters.insert(key.clone(), next);
                found.insert(key, next);
            }
            found
        };
        self.call("count_users", update).await
    }

    async fn read_counters(
        &self,
        _lane: Lane,
        keys: &[(&AppName, &str, &str)],
    ) -> Result<LoadedCounters, StoreError> {
        let read = |tables: &mut Tables, _| {
            let mut found = HashMap::new();
            for &(app, user, name) in keys {
                let key = (app.clone(), Box::from(user), Box::from(name));
                if let Some(&counter) = tables.counters.get(&key) {
                    found.insert(key, counter);
                }
            }
            found
        };
        self.call("read_counters", read).await
    }

    async fn handled_before(&self, ids: &[MessageId]) -> Result<HandledBefore, StoreError> {
        let messages = ids.iter().map(|id| self.tables().open[id].message.clone());
        let messages: Vec<_> = messages.collect();
        self.check_trap("handled_before", is_to_bad_user(&messages), ids.len())?;
        let read = |tables: &mut Tables, _| {
            let names = tables.deliveries.keys().chain(tables.waiting.keys());
            names.filter(|(id, ..)| ids.contains(id)).cloned().collect()
        };
        self.call("handled_before", read).await
    }

    async fn replace_older(&self, messages: &[Arc<Message>]) -> Result<Obsolete, StoreError> {
        self.check_trap("replace_older", is_to_bad_user(messages), messages.len())?;
        let end = |tables: &mut Tables, now| {
            let mut obsolete = Obsolete::new();
            for message in messages {
                let key = message.replace_id.expect("the others are not asked for");
                for name in tables.with_key(key) {
                    let (id, user, device) = &name;
                    let is_for_it = |recipient: &Recipient| {
                        let asked = recipient.device.as_ref();
                        let is_same = |asked| device.is_empty() || device == asked;
                        recipient.user == *user && asked.is_none_or(is_same)
                    };
                    if !message.recipients.iter().any(is_for_it) {
                        continue;
                    }
                    if *id > message.id {
                        obsolete.insert((message.id, user.clone(), device.clone()));
                    } else if *id < message.id {
                        tables.replace_free_wait(&name, now);
                    }
                }
            }
            obsolete
        };
        self.call("replace_older", end).await
    }

    async fn record(&self, node: NodeId, results: Arc<Results>) -> Result<Recorded, StoreError> {
        let store = |tables: &mut Tables, now| {
            let mut recorded = Recorded::default();
            let mut touched = BTreeSet::new();
            let deliveries = |partial: &Partial| partial.deliveries.len().max(1);
            let ends = results.finished.iter().map(|ended| ended.deliveries.len());
            let parts = results.partial.iter().map(deliveries);
            let rows =
                ends.chain(parts).sum::<usize>() + results.waits.len() + results.postponed.len();
            assert!((1..=2_000).contains(&rows), "{rows} rows");
            for finished in &results.finished {
                let id = finished.message.id;
                if !tables.holds(id, node) {
                    recorded.lost.push(id);
                    continue;
                }
                if let Some(campaign) = finished.message.campaign {
                    for ended in &finished.deliveries {
                        *tables
                            .campaign_counts
                            .entry((campaign.id, ended.status, ended.reason))
                            .or_default() += 1;
                    }
                    tables.open.remove(&id).expect("it is held");
                    continue;
                }
                for ended in &finished.deliveries {
                    tables.end(id, ended);
                }
                let open = tables.open.remove(&id).expect("it is held");
                tables
                    .finished
                    .insert(id, (finished.finished_at, open.story));
            }
            // Rows that begin to wait come first, so that their message does not finish before.
            for wait in &results.waits {
                let id = wait.message.id;
                let is_held = if wait.was_waiting {
                    tables.holds_row(id, &wait.user, &wait.device, node)
                } else {
                    tables.holds(id, node)
                };
                if is_held {
                    tables.store_wait(wait);
                } else {
                    recorded.lost.push(id);
                }
            }
            for batch in &results.postponed {
                let id = batch.source.id;
                if !tables.holds(id, node) {
                    recorded.lost.push(id);
                    continue;
                }
                let mut msg = tables.read(id, Some(batch.recipients.clone()));
                msg.id = MessageId::new();
                msg.done = Default::default();
                msg.is_partial = false;
                let mut story = Story::default();
                story.push(Entry::waiting(now, batch.reason, Some(batch.due_at)));
                tables.open.insert(
                    msg.id,
                    OpenMessage {
                        message: Arc::new(msg),
                        lease: None,
                        due_at: Some(batch.due_at),
                        story,
                    },
                );
            }
            for partial in &results.partial {
                let id = partial.message.id;
                let is_held = if partial.were_waiting {
                    partial.message.recipients.iter().all(|recipient| {
                        let device = recipient.device.as_deref().unwrap_or_default();
                        tables.holds_row(id, &recipient.user, device, node)
                    })
                } else {
                    tables.holds(id, node)
                };
                if is_held {
                    tables.end_parts(partial);
                    touched.insert(id);
                } else {
                    recorded.lost.push(id);
                }
            }
            for id in touched {
                tables.finish_if_over(id, now);
            }
            tables.events += results.events.len();
            recorded
        };
        // Without the lease, nobody asks what is lost.
        let recorded = self.insist("record", node, store).await;
        Ok(recorded.unwrap_or_default())
    }

    async fn remove_gone(&self, gone: Vec<GoneDevice>) -> Result<Vec<GoneOutcome>, StoreError> {
        let remove = |tables: &mut Tables, now| {
            let outcomes = gone.iter().map(|gone| {
                let name = (gone.user.clone(), gone.device.clone());
                let registered_at = tables.registered.get(&name).copied();
                let Some(device) = tables.devices.get_mut(&name) else {
                    return GoneOutcome::Removed;
                };
                let is_gone = |address: &Address| address.hash(&gone.app) == gone.address_hash;
                if device.removed.is_some() {
                    GoneOutcome::Removed
                } else if !device.address.as_ref().is_some_and(is_gone) {
                    GoneOutcome::NewAddress(Box::new(device.clone()))
                } else if registered_at.is_some_and(|at| at > gone.not_after) {
                    GoneOutcome::RegisteredAgain
                } else {
                    device.address = None;
                    device.removed = Some((now, Reason::DeviceGone.into()));
                    GoneOutcome::Removed
                }
            });
            outcomes.collect()
        };
        self.call("remove_gone", remove).await
    }

    async fn remove_activity_tokens(
        &self,
        tokens: Vec<GoneActivityToken>,
    ) -> Result<(), StoreError> {
        let remove = |tables: &mut Tables, _| {
            tables.activities.retain(|entry| {
                !tokens.iter().any(|gone| {
                    entry.app == gone.app
                        && entry.user == gone.user
                        && entry.device == gone.device
                        && entry.kind == gone.kind
                        && entry.name == gone.name
                        && entry.token == gone.token
                })
            });
        };
        self.call("remove_activity_tokens", remove).await
    }

    async fn next_due(&self) -> Result<NextDue, StoreError> {
        let read = |tables: &mut Tables, _| {
            let first_message = |lane| tables.due_messages(lane).first().map(|(at, _)| *at);
            let first_waiting = |lane| tables.due_waiting(lane).first().map(|(at, _)| *at);
            NextDue {
                urgent_messages: first_message(Lane::Urgent),
                messages: first_message(Lane::Direct),
                campaign_messages: first_message(Lane::Campaign),
                urgent_waiting: first_waiting(Lane::Urgent),
                waiting: first_waiting(Lane::Direct),
                campaign_waiting: first_waiting(Lane::Campaign),
                campaigns: None,
                chores: None,
                lease_until: None,
            }
        };
        self.call("next_due", read).await
    }

    async fn take_messages(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<Message>, StoreError> {
        let take = |tables: &mut Tables, now| {
            let mut due = tables.due_messages(lane);
            due.retain(|(at, _)| *at <= now);
            due.truncate(limit as usize);
            let messages = due.into_iter().map(|(_, id)| {
                let row = tables.open.get_mut(&id).expect("it is due");
                row.lease = Some(node);
                tables.read(id, None)
            });
            messages.collect()
        };
        self.call("take_messages", take).await
    }

    async fn take_waiting(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<DueWait>, StoreError> {
        let take = |tables: &mut Tables, now| {
            let mut due = tables.due_waiting(lane);
            due.retain(|(at, _)| *at <= now);
            due.truncate(limit as usize);
            let waits = due.into_iter().map(|(_, name)| {
                let row = tables.waiting.get_mut(&name).expect("it is due");
                row.lease = Some(node);
                let (provider, tries, story) = (row.provider, row.tries, row.story.clone());
                let (id, user, device) = name;
                let recipient = Recipient {
                    user: user.clone(),
                    device: (!device.is_empty()).then(|| device.clone()),
                };
                DueWait {
                    message: Arc::new(tables.read(id, Some(vec![recipient]))),
                    user,
                    device,
                    provider,
                    tries,
                    story,
                }
            });
            waits.collect()
        };
        self.call("take_waiting", take).await
    }

    async fn release(&self, node: NodeId, held: Held, reason: Reason) -> Result<(), StoreError> {
        let release = |tables: &mut Tables, now| {
            for id in &held.messages {
                if tables.holds(*id, node) {
                    let row = tables.open.get_mut(id).expect("it is held");
                    row.lease = None;
                    row.due_at = Some(now);
                    row.story.push(Entry::waiting(now, reason, None));
                }
            }
            for (id, user, device) in &held.waits {
                if tables.holds_row(*id, user, device, node) {
                    let name = (*id, user.clone(), device.clone());
                    let row = tables.waiting.get_mut(&name).expect("it is held");
                    row.lease = None;
                    row.due_at = now;
                    row.story.push(Entry::waiting(now, reason, None));
                }
            }
        };
        self.insist("release", node, release).await;
        Ok(())
    }

    async fn put_off(&self, node: NodeId, stuck: Stuck) -> Result<(), StoreError> {
        let Stuck {
            message,
            wait,
            is_told,
        } = &stuck;
        let id = message.id;
        let put_off = |tables: &mut Tables, now| {
            let due_at = message.expires_at.min(now + 60_000);
            let is_over = message.expires_at <= now;
            let entry = Entry::waiting(now, Reason::InternalError, None);
            let entry = (!is_told && !is_over).then_some(entry);
            let failed = |user: &str, device: &str| {
                ended(user, device, Status::Failed, Some(Reason::InternalError))
            };
            if let Some((user, device)) = wait {
                if !tables.holds_row(id, user, device, node) {
                    return;
                }
                let name = (id, user.clone(), device.clone());
                if is_over {
                    tables.waiting.remove(&name);
                    tables.end(id, &failed(user, device));
                } else {
                    let row = tables.waiting.get_mut(&name).expect("it is held");
                    (row.lease, row.due_at) = (None, due_at);
                    entry.into_iter().for_each(|entry| row.story.push(entry));
                }
            } else if tables.holds(id, node) {
                for recipient in message.recipients.iter().filter(|_| is_over) {
                    let mut names = tables.deliveries.keys().chain(tables.waiting.keys());
                    if !names.any(|(other, user, _)| (*other, user) == (id, &recipient.user)) {
                        let device = recipient.device.as_deref().unwrap_or_default();
                        tables.end(id, &failed(&recipient.user, device));
                    }
                }
                let row = tables.open.get_mut(&id).expect("it is held");
                (row.lease, row.due_at) = (None, (!is_over).then_some(due_at));
                entry.into_iter().for_each(|entry| row.story.push(entry));
            }
            tables.finish_if_over(id, now);
        };
        self.insist("put_off", node, put_off).await;
        Ok(())
    }

    async fn alert(&self, alert: Alert) -> Result<bool, StoreError> {
        self.check_trap("alert", alert.target.provider == ProviderKind::Apns, 1)?;
        let store = |tables: &mut Tables, _| {
            let is_it =
                |other: &Alert| (&other.target, other.reason) == (&alert.target, alert.reason);
            let is_new = !tables.alerts.iter().any(is_it);
            if is_new {
                tables.alerts.push(alert.clone());
            }
            is_new
        };
        self.call("alert", store).await
    }

    async fn recover(&self, alert: Alert) -> Result<bool, StoreError> {
        let store = |tables: &mut Tables, _| {
            let count = tables.alerts.len();
            tables
                .alerts
                .retain(|other| (&other.target, other.reason) != (&alert.target, alert.reason));
            tables.alerts.len() < count
        };
        self.call("recover", store).await
    }
}
