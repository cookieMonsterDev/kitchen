//! Tests of the whole dispatcher, with a store in memory and connections that answer by a script.

mod alerts;
mod campaigns;
mod costs;
mod interruptions;
mod network;
mod preview;
mod properties;
mod push_services;
mod records;
mod sending;

use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    time::Duration,
};

use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

use super::{Dispatcher, Parts, Records, Reservation, clock::Time};
use crate::{
    message::{Device, Ended, Message},
    model::{Lane, MessageId, ProviderKind, Status},
    outage::OutageLog,
    providers::{Provider, Providers, testing::FakeProvider},
    reason::{Reason, StoredReason},
    rules::Rules,
    shutdown::Shutdown,
    store::Lease,
    story::{Step, Story},
    telemetry::Metrics,
    testing::{APP, apns, device, fcm, message, urgent_message, user, user_device, web_push},
    webhooks::{EventBuilder, EventReceiver, handoff},
};
use network::{Network, Reply};
use push_services::PushServices;
use records::{BAD_USER, Failure, FakeRecords, Tables, Trap};

const SECOND: Duration = Duration::from_secs(1);

/// It has a provider for Apple.
const OTHER_APP: &str = "blog";

/// What differs between the worlds of the tests.
#[derive(Clone)]
struct Setup {
    /// Requests at the same time for each target.
    streams: usize,
    latency: Duration,
    /// Messages in a minute for each target.
    limit: Option<u32>,
    lease: Duration,
    has_push_services: bool,
    /// See [`PushServices::new`].
    panics_in: &'static str,
    /// Whether the alerts are checked too, which costs calls.
    has_alerts: bool,
    rules: Rules,
    events: EventBuilder,
    metrics: Metrics,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            streams: 100,
            latency: Duration::from_millis(50),
            limit: None,
            lease: Duration::from_hours(1000),
            has_push_services: false,
            panics_in: "",
            has_alerts: false,
            rules: Rules::default(),
            events: EventBuilder::default(),
            metrics: Metrics::default(),
        }
    }
}

struct World {
    setup: Setup,
    records: FakeRecords,
    network: Network,
    dispatcher: Arc<Dispatcher<FakeRecords>>,
    shutdown: Shutdown,
    run: Option<JoinHandle<()>>,
    /// Keeps the way to the webhooks open.
    _events: EventReceiver,
}

impl World {
    fn new(setup: Setup) -> Self {
        let mut world = Self::stopped(setup);
        world.start();
        world
    }

    /// One whose dispatcher does not run yet.
    fn stopped(setup: Setup) -> Self {
        let records = FakeRecords::new(Lease::for_tests(setup.lease));
        let network = Network::new(setup.streams, setup.latency);
        Self::with(setup, records, network)
    }

    fn with(setup: Setup, records: FakeRecords, network: Network) -> Self {
        let limit = setup.limit.and_then(NonZeroU32::new);
        let fake = |kind| FakeProvider {
            limit: limit.map(|limit| (limit, Duration::from_mins(1))),
            ..FakeProvider::new(APP, kind)
        };
        let mut providers: Vec<Arc<dyn Provider>> = vec![
            Arc::new(fake(ProviderKind::Apns)),
            Arc::new(fake(ProviderKind::Fcm)),
        ];
        if setup.has_push_services {
            providers.push(Arc::new(PushServices::new(setup.panics_in)));
        }
        let other = Arc::new(FakeProvider::new(OTHER_APP, ProviderKind::Apns));
        let providers = Providers::fake(APP, providers).and(OTHER_APP, vec![other]);
        let (event_sender, events) = handoff();
        let dispatcher = Dispatcher::new(Parts {
            records: records.clone(),
            providers: Arc::new(providers),
            rules: Arc::new(setup.rules.clone()),
            connect: network.connect(),
            events: setup.events.clone(),
            event_sender,
            chores: Arc::new(Notify::new()),
            metrics: setup.metrics.clone(),
            database_outages: Arc::new(OutageLog::new("the database")),
        });
        Self {
            setup,
            records,
            network,
            dispatcher,
            shutdown: Shutdown::default(),
            run: None,
            _events: events,
        }
    }

    /// Another node with the same tables and providers, after this one ended.
    fn restarted(self) -> Self {
        let mut world = Self::with(self.setup, self.records, self.network);
        world.start();
        world
    }

    fn start(&mut self) {
        let (dispatcher, shutdown) = (Arc::clone(&self.dispatcher), self.shutdown.clone());
        let has_alerts = self.setup.has_alerts;
        self.run = Some(tokio::spawn(async move {
            if has_alerts {
                dispatcher.run(shutdown).await;
            } else {
                dispatcher.run_without_alerts(&shutdown).await;
            }
        }));
    }

    fn register(&self, devices: impl IntoIterator<Item = Device>) {
        let mut tables = self.records.tables();
        for device in devices {
            let name = (device.user.clone(), device.id.clone());
            tables.devices.insert(name, device);
        }
    }

    fn reserve(&self, lane: Lane, messages: usize) -> Result<Reservation, Reason> {
        let node = self.records.lease().node();
        let bytes = messages * 1000;
        self.dispatcher
            .reserve(node, &APP.into(), lane, messages, bytes)
    }

    /// Accepts messages as the API does.
    fn send(&self, messages: impl IntoIterator<Item = Message>) -> Vec<Arc<Message>> {
        self.send_accepted(messages.into_iter().map(now_accepted))
    }

    fn send_accepted(&self, messages: impl Iterator<Item = Message>) -> Vec<Arc<Message>> {
        let messages: Vec<_> = messages.map(Arc::new).collect();
        let lane = messages[0].lane;
        let bytes = messages.iter().map(|message| message.memory()).sum();
        let node = self.records.lease().node();
        let (app, count) = (&messages[0].app, messages.len());
        let reserved = self.dispatcher.reserve(node, app, lane, count, bytes);
        for message in &messages {
            let room = reserved.as_ref().map(|_| node).map_err(|reason| *reason);
            self.records.accept(message, room);
        }
        match reserved {
            Ok(reservation) => self.dispatcher.send(messages.clone(), reservation),
            Err(_) => self.dispatcher.wake(),
        }
        messages
    }

    /// Waits until all messages have ended.
    async fn finish(&self) {
        let is_over = async {
            while !self.records.tables().open.is_empty() {
                self.check();
                sleep(SECOND).await;
            }
        };
        let is_over = timeout(Duration::from_hours(24), is_over).await;
        is_over.expect("all messages end within a day");
    }

    /// Shows the panic of the dispatcher.
    fn check(&self) {
        let has_ended = self.run.as_ref().is_some_and(JoinHandle::is_finished);
        let is_stopping = self.shutdown.stop.is_cancelled();
        assert!(!has_ended || is_stopping, "the dispatcher ended");
    }

    /// Stops the dispatcher and returns how long that took.
    async fn stop(&mut self) -> Duration {
        let start = Instant::now();
        self.shutdown.stop.cancel();
        let run = self.run.take().expect("it runs");
        run.await.expect("no panic");
        start.elapsed()
    }

    fn ended(&self, message: MessageId, user: &str, device: &str) -> Ended {
        let name = (message, user.into(), device.into());
        let tables = self.records.tables();
        let ended = tables.deliveries.get(&name);
        ended.expect("the delivery has ended").clone()
    }
}

/// A message like this one, but accepted now on the clock of the test. Its ID is higher than those
/// before it, as on a real node.
fn now_accepted(mut message: Message) -> Message {
    static ACCEPTED: AtomicU32 = AtomicU32::new(0);
    let now = Time::now().millis;
    let lifetime = message.expires_at - message.id.created_at();
    message.id = MessageId::first_at(now).nth(ACCEPTED.fetch_add(1, Relaxed));
    message.expires_at = now + lifetime;
    message
}

/// Users with a phone each, whose addresses are their names.
fn phones(users: Range<usize>) -> impl Iterator<Item = Device> {
    users.map(|number| device(&number.to_string(), "phone", apns(&number.to_string())))
}

fn to_each(users: Range<usize>) -> impl Iterator<Item = Message> {
    users.map(|number| message([user(&number.to_string())]))
}

fn to_all(users: Range<usize>) -> Message {
    message(users.map(|number| user(&number.to_string())))
}

fn urgent(name: &str) -> Message {
    Arc::into_inner(urgent_message([user(name)])).expect("nobody else has it")
}

/// The steps before the end, with their reasons.
fn steps(ended: &Ended) -> Vec<(Step, Option<Reason>)> {
    let entries = ended.story.entries().iter();
    let steps = entries.map(|entry| {
        let reason = entry.reason.as_ref().map(|reason| match reason {
            StoredReason::Known(reason) => *reason,
            StoredReason::Unknown(_) => panic!("this version stored it"),
        });
        (entry.step, reason)
    });
    steps.collect()
}

fn waits(ended: &Ended) -> Vec<Reason> {
    let steps = steps(ended).into_iter();
    let waits = steps.filter(|(step, _)| *step == Step::Waiting);
    waits.filter_map(|(_, reason)| reason).collect()
}

fn count_by_end(world: &World) -> BTreeMap<(Status, Option<Reason>), usize> {
    let mut counts = BTreeMap::new();
    for ended in world.records.tables().deliveries.values() {
        *counts.entry((ended.status, ended.reason)).or_default() += 1;
    }
    counts
}

/// The one end that all of them have.
fn all_accepted(count: usize) -> BTreeMap<(Status, Option<Reason>), usize> {
    [((Status::Accepted, None), count)].into()
}
