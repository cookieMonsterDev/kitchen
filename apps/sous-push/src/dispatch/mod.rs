//! Brings accepted messages to the providers, and their results to the store.
//!
//! Messages come from the API through memory, or from the tables when they had to wait. A loader reads
//! the devices of many recipients at once and asks [`crate::decision`]. What is ready goes to the
//! outbox of its target, where the connections take it. Results are collected for a moment and stored
//! together.

mod alerts;
mod budget;
mod clock;
mod delivery;
mod due;
mod guard;
mod intake;
mod loader;
mod outbox;
mod pause;
mod preview;
mod recorder;
mod targets;
#[cfg(test)]
mod tests;
mod tracker;

use std::{
    collections::BTreeSet,
    panic::resume_unwind,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use tokio::{
    sync::Notify,
    task::{JoinError, JoinSet},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    message::{Device, Message},
    model::{AppName, Lane, MessageId, Millis, NodeId, ProviderKind},
    outage::OutageLog,
    providers::{Provider, Providers, TargetKey},
    reason::Reason,
    rules::Rules,
    shutdown::Shutdown,
    store::{
        ActivityToken, Alert, Asked, AskedActivity, CounterAsk, DueWait, GoneActivityToken,
        GoneDevice, GoneOutcome, HandledBefore, Held, Lease, LoadedCounters, LoadedUsers, NextDue,
        Obsolete, Recorded, Results, ShownAgain, Store, StoreError, Stuck,
    },
    telemetry::{Buffer, Metrics},
    transport::{ConnectionState, Target, TargetHandle},
    webhooks::{EventBuilder, EventSender},
};
use budget::{Budget, Size};
use clock::Time;
use intake::{Intake, Item};
use loader::Begun;
use recorder::Inbox;
use targets::Targets;
use tracker::{DELIVERY_BYTES, Note, What};

pub use delivery::Delivery;
#[cfg(test)]
pub(crate) use delivery::facts_of_for_tests;
pub use intake::Reservation;
pub use loader::Look;
pub use outbox::TargetWork;
pub use preview::{
    Assumption, CampaignPartPreview, CampaignPlan, CampaignPreview, Preview, PreviewCounts,
    PreviewDevice, PreviewPayload,
};

/// What the dispatcher needs of the store. Tests have one in memory, which also counts the calls.
pub trait Records: Clone + Send + Sync + 'static {
    fn lease(&self) -> &Lease;

    fn load(
        &self,
        lane: Lane,
        asked: &[Asked<'_>],
        with_locale: bool,
    ) -> impl Future<Output = Result<Vec<(u32, Device)>, StoreError>> + Send;

    fn load_users(
        &self,
        lane: Lane,
        asked: &[(&AppName, &str)],
    ) -> impl Future<Output = Result<LoadedUsers, StoreError>> + Send;

    fn forget_clears(
        &self,
        shown: &BTreeSet<ShownAgain>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    fn load_activities(
        &self,
        lane: Lane,
        asked: &[AskedActivity<'_>],
    ) -> impl Future<Output = Result<Vec<ActivityToken>, StoreError>> + Send;

    fn count_users(
        &self,
        lane: Lane,
        asks: &[CounterAsk],
        now: Millis,
    ) -> impl Future<Output = Result<LoadedCounters, StoreError>> + Send;

    fn read_counters(
        &self,
        lane: Lane,
        keys: &[(&AppName, &str, &str)],
    ) -> impl Future<Output = Result<LoadedCounters, StoreError>> + Send;

    fn handled_before(
        &self,
        ids: &[MessageId],
    ) -> impl Future<Output = Result<HandledBefore, StoreError>> + Send;

    fn replace_older(
        &self,
        messages: &[Arc<Message>],
    ) -> impl Future<Output = Result<Obsolete, StoreError>> + Send;

    /// Tries again until the results are stored or `node` lost its lease. An error means that this can
    /// never succeed.
    fn record(
        &self,
        node: NodeId,
        results: Arc<Results>,
    ) -> impl Future<Output = Result<Recorded, StoreError>> + Send;

    fn remove_gone(
        &self,
        devices: Vec<GoneDevice>,
    ) -> impl Future<Output = Result<Vec<GoneOutcome>, StoreError>> + Send;

    fn remove_activity_tokens(
        &self,
        tokens: Vec<GoneActivityToken>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    fn next_due(&self) -> impl Future<Output = Result<NextDue, StoreError>> + Send;

    fn take_messages(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<Message>, StoreError>> + Send;

    fn take_waiting(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<DueWait>, StoreError>> + Send;

    /// Tries again like [`Self::record`].
    fn release(
        &self,
        node: NodeId,
        held: Held,
        reason: Reason,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// Tries again like [`Self::record`].
    fn put_off(
        &self,
        node: NodeId,
        stuck: Stuck,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    fn alert(&self, alert: Alert) -> impl Future<Output = Result<bool, StoreError>> + Send;

    fn recover(&self, alert: Alert) -> impl Future<Output = Result<bool, StoreError>> + Send;
}

/// Delegates to the methods of the same names.
impl Records for Store {
    fn lease(&self) -> &Lease {
        self.lease()
    }

    async fn load(
        &self,
        lane: Lane,
        asked: &[Asked<'_>],
        with_locale: bool,
    ) -> Result<Vec<(u32, Device)>, StoreError> {
        self.load(lane, asked, with_locale).await
    }

    async fn load_users(
        &self,
        lane: Lane,
        asked: &[(&AppName, &str)],
    ) -> Result<LoadedUsers, StoreError> {
        self.load_users(lane, asked).await
    }

    async fn forget_clears(&self, shown: &BTreeSet<ShownAgain>) -> Result<(), StoreError> {
        self.forget_clears(shown).await
    }

    async fn load_activities(
        &self,
        lane: Lane,
        asked: &[AskedActivity<'_>],
    ) -> Result<Vec<ActivityToken>, StoreError> {
        self.load_activities(lane, asked).await
    }

    async fn count_users(
        &self,
        lane: Lane,
        asks: &[CounterAsk],
        now: Millis,
    ) -> Result<LoadedCounters, StoreError> {
        self.count_users(lane, asks, now).await
    }

    async fn read_counters(
        &self,
        lane: Lane,
        keys: &[(&AppName, &str, &str)],
    ) -> Result<LoadedCounters, StoreError> {
        self.read_counters(lane, keys).await
    }

    async fn handled_before(&self, ids: &[MessageId]) -> Result<HandledBefore, StoreError> {
        self.handled_before(ids).await
    }

    async fn replace_older(&self, messages: &[Arc<Message>]) -> Result<Obsolete, StoreError> {
        self.replace_older(messages).await
    }

    async fn record(&self, node: NodeId, results: Arc<Results>) -> Result<Recorded, StoreError> {
        self.record(node, results).await
    }

    async fn remove_gone(&self, devices: Vec<GoneDevice>) -> Result<Vec<GoneOutcome>, StoreError> {
        self.remove_gone(devices).await
    }

    async fn remove_activity_tokens(
        &self,
        tokens: Vec<GoneActivityToken>,
    ) -> Result<(), StoreError> {
        self.remove_activity_tokens(tokens).await
    }

    async fn next_due(&self) -> Result<NextDue, StoreError> {
        self.next_due().await
    }

    async fn take_messages(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<Message>, StoreError> {
        self.take_messages(node, lane, limit).await
    }

    async fn take_waiting(
        &self,
        node: NodeId,
        lane: Lane,
        limit: u32,
    ) -> Result<Vec<DueWait>, StoreError> {
        self.take_waiting(node, lane, limit).await
    }

    async fn release(&self, node: NodeId, held: Held, reason: Reason) -> Result<(), StoreError> {
        self.release(node, held, reason).await
    }

    async fn put_off(&self, node: NodeId, stuck: Stuck) -> Result<(), StoreError> {
        self.put_off(node, stuck).await
    }

    async fn alert(&self, alert: Alert) -> Result<bool, StoreError> {
        self.alert(alert).await
    }

    async fn recover(&self, alert: Alert) -> Result<bool, StoreError> {
        self.recover(alert).await
    }
}

/// Opens the connections of a target. In a node that is [`crate::transport::connect`]. A test can take
/// the jobs of the work itself and answer them.
pub type Connect = Box<dyn Fn(Arc<TargetWork>, Target) -> TargetHandle + Send + Sync>;

/// What a dispatcher works with.
pub struct Parts<R = Store> {
    pub records: R,
    pub providers: Arc<Providers>,
    pub rules: Arc<Rules>,
    pub connect: Connect,
    /// For `message.delayed`. The store adds the events of messages that end.
    pub events: EventBuilder,
    pub event_sender: EventSender,
    /// Told when a chore is due, or when a node stopped without leaving, because the dispatcher looks
    /// for the next due time anyway.
    pub chores: Arc<Notify>,
    pub metrics: Metrics,
    pub database_outages: Arc<OutageLog>,
}

pub struct Dispatcher<R = Store> {
    records: R,
    hub: Arc<Hub>,
    intake: Intake,
    begun: Begun,
    targets: Targets,
    event_sender: EventSender,
    chores: Arc<Notify>,
    /// Told when a campaign part becomes due or a campaign is created/resumed.
    campaigns: Arc<Notify>,
    /// Something in the tables may be due.
    due: Notify,
    database_outages: Arc<OutageLog>,
    /// Optional callback invoked after `device_offline` waits commit so a direct WebSocket that
    /// connected during the recorder batch window wakes them immediately.
    offline_stored: OnceLock<OfflineHook>,
}

/// Callback invoked after `device_offline` waiting rows commit to the store.
pub type OfflineHook = Arc<dyn Fn(&AppName, &str, &str) + Send + Sync>;

/// What a dispatcher shares with the connections of its targets.
struct Hub {
    lease: Lease,
    providers: Arc<Providers>,
    rules: Arc<Rules>,
    is_stopping: AtomicBool,
    /// Memory for deliveries, from the loader until their results are stored.
    places: Arc<Budget>,
    inbox: Arc<Inbox>,
    /// Told when a target has room again.
    room: Notify,
    /// How often a target has no room for one of the lanes.
    full: AtomicUsize,
    events: EventBuilder,
    metrics: Metrics,
}

/// The last 1,024 deliveries are only for urgent messages.
const PLACES: [Size; 3] = {
    const fn places(count: usize) -> Size {
        // Each needs memory for itself, and about as much for its part of a message.
        let bytes = count * 3 * DELIVERY_BYTES;
        Size { count, bytes }
    }
    [places(8_192), places(7_168), places(6_144)]
};

/// How often the state of all targets is looked at.
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// After `shutdown.abort`, the time for connections to give their deliveries back, and for the database
/// to store them. The server waits a little longer.
pub const GIVE_BACK_TIME: Duration = Duration::from_secs(4);

/// A target, for `GET /v1/apps/{app}/providers`.
#[derive(Clone, Debug)]
pub struct TargetReport {
    pub key: TargetKey,
    pub connections: ConnectionState,
    /// Deliveries that wait for a connection.
    pub queued: usize,
    pub paused: Option<(Millis, Reason)>,
}

/// Why a call to the database has no answer.
enum Unanswered {
    /// This node stops, or it lost its lease.
    GaveUp,
    /// The call can never succeed.
    Hopeless,
}

impl Hub {
    fn is_stopping(&self) -> bool {
        self.is_stopping.load(SeqCst)
    }

    /// The providers of an app. `None` when the app is not in the configuration any more.
    fn providers_of(&self, app: &AppName) -> Option<&[Arc<dyn Provider>]> {
        let any = self.providers.get(app, ProviderKind::Apns);
        let is_known = any.err() != Some(Reason::AppNotConfigured);
        is_known.then(|| self.providers.enabled(app))
    }
}

impl<R: Records> Dispatcher<R> {
    pub fn new(parts: Parts<R>) -> Arc<Self> {
        let hub = Arc::new(Hub {
            lease: parts.records.lease().clone(),
            providers: parts.providers,
            rules: parts.rules,
            is_stopping: AtomicBool::new(false),
            places: Budget::new(PLACES),
            inbox: Arc::default(),
            room: Notify::new(),
            full: AtomicUsize::new(0),
            events: parts.events,
            metrics: parts.metrics,
        });
        Arc::new(Self {
            records: parts.records,
            targets: Targets::new(parts.connect, Arc::clone(&hub)),
            hub,
            intake: Intake::default(),
            begun: Begun::default(),
            event_sender: parts.event_sender,
            chores: parts.chores,
            campaigns: Arc::new(Notify::new()),
            due: Notify::new(),
            database_outages: parts.database_outages,
            offline_stored: OnceLock::new(),
        })
    }

    /// Registers a hook invoked after `device_offline` waiting rows commit to the store.
    pub fn set_offline_hook(&self, hook: OfflineHook) {
        let _ = self.offline_stored.set(hook);
    }

    /// Shared notification handle woken when a campaign part is due or a campaign is created or
    /// resumed.
    pub fn campaigns_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.campaigns)
    }

    /// Wakes the campaign feeder immediately (e.g. after campaign creation or resume).
    pub fn wake_campaigns(&self) {
        self.campaigns.notify_one();
    }

    /// Backpressure check for the campaign feeder BEFORE reading a page for `(app, provider)`.
    /// Returns `Some(reason)` if this provider's targets are paused/full or lane 2 already has at
    /// least `max_queued` batches buffered for this `(app, provider)`.
    pub fn campaign_backpressure(
        &self,
        app: &AppName,
        provider: ProviderKind,
        max_queued: usize,
    ) -> Option<Reason> {
        if self.hub.is_stopping() {
            return Some(Reason::ServerRestarted);
        }
        if !self.hub.lease.allows_tries() {
            return Some(Reason::ServerBusy);
        }
        if let Some(reason) = self.targets.holds_campaign(app, provider) {
            return Some(reason);
        }
        if self.intake.campaigns.count_for(app, provider) >= max_queued {
            return Some(Reason::ServerBusy);
        }
        if self.intake.budget.free(Lane::Campaign).count == 0 {
            return Some(Reason::ServerBusy);
        }
        None
    }

    /// Hands newly created, leased campaign batches directly to the lane-2 campaign loader.
    pub fn send_campaign(
        &self,
        messages: Vec<Arc<Message>>,
        provider: ProviderKind,
        reservation: Reservation,
    ) {
        let Reservation { mut portion, node } = reservation;
        let items: Vec<Item> = messages
            .into_iter()
            .map(|message| Item {
                due_at: message.id.created_at(),
                node,
                wait: None,
                campaign_provider: Some(provider),
                portion: portion.split(Size {
                    count: 1,
                    bytes: message.memory(),
                }),
                message,
            })
            .collect();
        if !items.is_empty() {
            self.enqueue(Lane::Campaign, items);
        }
    }

    /// Memory for messages of an app, before they are stored with the lease of `node`. When there is no
    /// room, or this lease ends soon, it says why they wait: then they are stored without one, and
    /// [`Self::wake`] is called.
    pub fn reserve(
        &self,
        node: NodeId,
        app: &AppName,
        lane: Lane,
        messages: usize,
        bytes: usize,
    ) -> Result<Reservation, Reason> {
        let lease = &self.hub.lease;
        if lease.node() != node || !lease.allows_tries() {
            return Err(Reason::ServerBusy);
        }
        let size = Size {
            count: messages,
            bytes,
        };
        let Some(portion) = self.intake.budget.try_take(lane, size) else {
            return Err(self.intake.queue(lane).reason_now(app));
        };
        // A stop waits for all that is taken. This one may come too late for that.
        if self.hub.is_stopping() {
            return Err(Reason::ServerRestarted);
        }
        Ok(Reservation { portion, node })
    }

    /// Takes over messages after their commit. It never waits.
    pub fn send(&self, messages: Vec<Arc<Message>>, reservation: Reservation) {
        let Reservation { mut portion, node } = reservation;
        let mut by_lane: [Vec<Item>; 3] = Default::default();
        for message in messages {
            let lane = message.lane;
            let item = Item {
                due_at: message.id.created_at(),
                node,
                wait: None,
                campaign_provider: None,
                portion: portion.split(Size {
                    count: 1,
                    bytes: message.memory(),
                }),
                message,
            };
            by_lane[lane as usize].push(item);
        }
        for (lane, items) in Lane::ALL.iter().zip(by_lane) {
            if !items.is_empty() {
                self.enqueue(*lane, items);
            }
        }
    }

    /// Gives items to their loader, or back to the table when this node stops.
    fn enqueue(&self, lane: Lane, items: Vec<Item>) {
        if let Err(items) = self.intake.queue(lane).push(items) {
            self.give_back(items);
        }
    }

    /// Feeds external delivery receipt counts (such as Huawei dead-token receipts) into an open
    /// target's alert window.
    pub fn record_receipt_counts(
        &self,
        app: &AppName,
        provider: ProviderKind,
        counts: crate::providers::AnswerCounts,
    ) {
        let key = TargetKey {
            app: app.clone(),
            provider,
            scope: "".into(),
        };
        if let Some(target) = self.targets.find(&key) {
            target.record_answers(counts);
        }
    }

    fn give_back(&self, items: Vec<Item>) {
        let reason = Reason::ServerRestarted;
        let notes = items.into_iter().map(|item| Note {
            node: item.node,
            what: What::GivenBack(item.held(), reason),
            portion: Some(item.portion),
        });
        self.hub.inbox.add(&mut notes.collect());
    }

    /// Something in the tables may be due now.
    pub fn wake(&self) {
        self.due.notify_one();
    }

    /// The targets of an app that this node uses.
    pub fn targets(&self, app: &AppName) -> Vec<TargetReport> {
        let now = Time::now();
        let targets = self.targets.all().into_iter();
        let targets = targets.filter(|target| target.key().app == *app);
        targets.map(|target| target.report(now)).collect()
    }

    /// Runs until `shutdown.stop`. Then it gives back what was not sent, and ends when all requests in
    /// flight have an answer and are recorded. After `shutdown.abort` it only waits for a moment.
    pub async fn run(self: Arc<Self>, shutdown: Shutdown) {
        tokio::join!(
            Arc::clone(&self).run_without_alerts(&shutdown),
            shutdown.stop.run_until_cancelled(self.watch_for_alerts()),
        );
    }

    async fn run_without_alerts(self: Arc<Self>, shutdown: &Shutdown) {
        let Shutdown { stop, abort } = shutdown;
        let over = CancellationToken::new();
        let mut recorder = JoinSet::new();
        recorder.spawn({
            let (dispatcher, over, abort) = (Arc::clone(&self), over.clone(), abort.clone());
            async move { dispatcher.record_results(over, abort).await }
        });
        let mut parts = JoinSet::new();
        for lane in Lane::ALL {
            let (dispatcher, stop, lane) = (Arc::clone(&self), stop.clone(), *lane);
            parts.spawn(async move { dispatcher.load_messages(lane, stop).await });
        }
        parts.spawn({
            let (dispatcher, stop) = (Arc::clone(&self), stop.clone());
            async move { dispatcher.take_due(stop).await }
        });
        parts.spawn({
            let (dispatcher, stop) = (Arc::clone(&self), stop.clone());
            async move {
                stop.run_until_cancelled(dispatcher.watch_targets()).await;
            }
        });

        tokio::select! {
            () = stop.cancelled() => {}
            // Before the stop, they only end with a panic.
            Some(ended) = parts.join_next() => check(ended),
            Some(ended) = recorder.join_next() => check(ended),
        }
        self.stop();
        let everything_ends = async {
            while let Some(ended) = parts.join_next().await {
                check(ended);
            }
            self.intake.budget.emptied().await;
            self.hub.places.emptied().await;
            over.cancel();
            while let Some(ended) = recorder.join_next().await {
                check(ended);
            }
        };
        tokio::pin!(everything_ends);
        tokio::select! {
            () = &mut everything_ends => {}
            () = abort.cancelled() => {
                let _ = timeout(GIVE_BACK_TIME, everything_ends).await;
            }
        }
    }

    /// Takes nothing more, and gives back what waits in memory.
    fn stop(&self) {
        self.hub.is_stopping.store(true, SeqCst);
        for queue in [
            &self.intake.urgent,
            &self.intake.others,
            &self.intake.campaigns,
        ] {
            self.give_back(queue.close());
        }
        for target in self.targets.all() {
            target.give_back();
        }
    }

    async fn watch_targets(&self) {
        loop {
            sleep(SWEEP_INTERVAL).await;
            let now = Time::now();
            for target in self.targets.all() {
                target.look_after(now);
            }
            self.begun.clean_up();
            let metrics = &self.hub.metrics;
            metrics.memory(Buffer::Intake, self.intake.budget.used().bytes);
            metrics.memory(Buffer::InFlight, self.hub.places.used().bytes);
        }
    }

    /// Repeats a call to the database, see [`Lease::insist`].
    async fn insist<T, F>(
        &self,
        node: NodeId,
        give_up: &CancellationToken,
        call: impl Fn() -> F,
    ) -> Result<T, Unanswered>
    where
        F: Future<Output = Result<T, StoreError>>,
    {
        let (lease, outages) = (&self.hub.lease, &self.database_outages);
        let answer = lease.insist(node, give_up, outages, |_| call()).await;
        let hopeless = |error| {
            // The store tells more about one that is too slow.
            if !matches!(error, StoreError::TooSlow) {
                warn!(%error, "a call to the database can never succeed");
            }
            Unanswered::Hopeless
        };
        answer.map_err(hopeless)?.ok_or(Unanswered::GaveUp)
    }
}

/// Passes on the panic of a task.
fn check(ended: Result<(), JoinError>) {
    if let Err(error) = ended
        && let Ok(panic) = error.try_into_panic()
    {
        resume_unwind(panic);
    }
}
