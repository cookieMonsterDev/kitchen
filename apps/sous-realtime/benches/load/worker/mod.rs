//! A thread of the generator: one event loop with its share of the connections and messages.

mod actions;
mod api;
mod clients;
mod outage;
mod socket;

use std::{
    collections::BTreeMap,
    io::{self, ErrorKind},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use mio::{Events, Poll, Token};
use slab::Slab;

use crate::{
    http::ApiRequests,
    options::{Action, Options},
    payload::Stamp,
    protocol::Reader,
    schedule::{Schedule, Turn},
    statistics::{Received, Statistics},
};
use api::{ApiConnection, Method, Request};
use clients::{Client, Connection};

const BUFFER_LEN: usize = 1024 * 1024;

/// Messages that a thread sends before it reads again.
const MOST_SENDS: usize = 64;

/// The longest wait, after which a thread looks at what the others do.
const LONGEST_WAIT: Duration = Duration::from_millis(20);

const FIRST_API_TOKEN: usize = usize::MAX / 2;

/// In nanoseconds since the start of the generator.
#[derive(Clone, Copy, Debug)]
pub struct Timeline {
    pub start: u64,
    pub measure_from: u64,
    pub measure_until: u64,
}

/// Something that happens at a fixed rate, as far as this thread does it.
struct Task {
    schedule: Schedule,
    turn: Option<Turn>,
}

impl Task {
    fn new(schedule: Schedule) -> Self {
        Self {
            schedule,
            turn: None,
        }
    }

    fn start(&mut self) {
        self.turn = self.schedule.first();
    }

    fn go_on_after(&mut self, turn: Turn) {
        self.turn = self.schedule.after(turn);
    }
}

impl Timeline {
    fn is_measured(&self, time: u64) -> bool {
        (self.measure_from..self.measure_until).contains(&time)
    }
}

/// What the threads tell each other.
pub struct Shared {
    epoch: Instant,
    /// Set once all connections are open.
    pub timeline: OnceLock<Timeline>,
    pub is_stopped: AtomicBool,
    /// Counts a client that has come back a second time.
    pub subscribed: AtomicU64,
    /// Connections that ended before they had subscribed.
    pub failed: AtomicU64,
    /// Threads that have sent all their messages.
    pub finished: AtomicU64,
    pub expected: AtomicU64,
    pub measured_delivered: AtomicU64,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            timeline: OnceLock::new(),
            is_stopped: AtomicBool::new(false),
            subscribed: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            finished: AtomicU64::new(0),
            expected: AtomicU64::new(0),
            measured_delivered: AtomicU64::new(0),
        }
    }

    pub fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }
}

pub struct Worker {
    options: Arc<Options>,
    shared: Arc<Shared>,
    thread: u64,
    poll: Poll,
    buffer: Box<[u8]>,
    reader: Reader,
    api_requests: ApiRequests,
    connections: Slab<Connection>,
    /// Clients that may connect again at a time, which comes first in the key. The number of the
    /// client follows.
    absent: BTreeMap<(u64, u64), Client>,
    /// When the outage ends, once it has begun.
    outage_end: Option<u64>,
    /// The connections of the plan in their order.
    members: Vec<usize>,
    next_connection: u64,
    opening: u64,
    last_check: u64,
    api_connections: Vec<ApiConnection>,
    free_api_connections: Vec<usize>,
    actions: Task,
    presence_reads: Task,
    is_finished: bool,
    timeline: Option<Timeline>,
    /// How long this thread has had nothing to do, in nanoseconds.
    idle_time: u64,
    /// The time and the idle time at the start of the window.
    window_start: Option<(u64, u64)>,
    is_window_over: bool,
    statistics: Statistics,
    reported: (u64, u64),
}

impl Worker {
    pub fn new(options: Arc<Options>, shared: Arc<Shared>, thread: u64) -> io::Result<Self> {
        let poll = Poll::new()?;
        let plan = &options.plan;
        let api_senders = options.threads.min(options.api_connections);
        let schedule = |rate, senders| {
            Task::new(Schedule {
                rate,
                total: options.turns(rate),
                senders,
                threads: options.threads,
                thread,
            })
        };
        let actions = match plan.action {
            Action::PublishThroughApi => schedule(plan.rate, api_senders),
            _ => schedule(plan.rate, plan.actors),
        };
        let presence_reads = schedule(plan.presence_reads, api_senders);
        let mut worker = Self {
            poll,
            buffer: vec![0; BUFFER_LEN].into(),
            reader: Reader::new(
                options.encoding,
                options.payload_len,
                plan.activity().is_some(),
            ),
            api_requests: ApiRequests::new(
                options.api_address(),
                &options.api_key,
                options.payload_len,
            ),
            connections: Slab::new(),
            absent: BTreeMap::new(),
            outage_end: None,
            members: Vec::new(),
            next_connection: thread,
            opening: 0,
            last_check: 0,
            api_connections: Vec::new(),
            free_api_connections: Vec::new(),
            actions,
            presence_reads,
            is_finished: false,
            timeline: None,
            idle_time: 0,
            window_start: None,
            is_window_over: false,
            statistics: Statistics::default(),
            reported: (0, 0),
            options,
            shared,
            thread,
        };
        let plan = &worker.options.plan;
        let publishes_through_api = plan.rate > 0 && plan.action == Action::PublishThroughApi;
        if publishes_through_api || plan.presence_reads > 0 {
            for _ in
                (thread..worker.options.api_connections).step_by(worker.options.threads as usize)
            {
                let key = worker.api_connections.len();
                let connection = worker.open_api_connection(key)?;
                worker.api_connections.push(connection);
                worker.free_api_connections.push(key);
            }
        }
        Ok(worker)
    }

    pub fn run(mut self) -> io::Result<Statistics> {
        let mut events = Events::with_capacity(1024);
        while !self.shared.is_stopped.load(Ordering::Relaxed) {
            let (round_start, turns) = (self.shared.now(), self.turns());
            self.follow_timeline();
            self.open_connections();
            self.close_stalled_connections();
            self.take_due_turns();
            self.report_progress();
            let wait_start = self.shared.now();
            match self.poll.poll(&mut events, Some(self.time_to_wait())) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => result?,
            }
            let had_work = !events.is_empty() || self.turns() != turns;
            let idle_since = if had_work { wait_start } else { round_start };
            self.idle_time += self.shared.now() - idle_since;
            for event in &events {
                match event.token() {
                    Token(token) if token >= FIRST_API_TOKEN => {
                        self.on_api_event(token - FIRST_API_TOKEN, event)?;
                    }
                    Token(key) => self.on_event(key, event),
                }
                // Reading from many subscribers must not delay the next message.
                self.take_due_turns();
            }
        }
        Ok(self.statistics)
    }

    fn follow_timeline(&mut self) {
        let Some(timeline) = self.timeline else {
            if let Some(&timeline) = self.shared.timeline.get() {
                self.timeline = Some(timeline);
                self.actions.start();
                self.presence_reads.start();
                let total = self.actions.schedule.total;
                let messages = total.div_ceil(self.options.plan.channels);
                for (_, connection) in &mut self.connections {
                    connection.client.received = Received::with_capacity(messages);
                }
            }
            return;
        };
        let now = self.shared.now();
        if let Some(outage) = self.options.plan.outage
            && self.outage_end.is_none()
            && now >= timeline.measure_from
        {
            let end = timeline.measure_from + outage.duration.as_nanos() as u64;
            self.cut_connections(end);
        }
        // Only the return of the clients shows whether this thread is fast enough for it.
        let busy_from = self.outage_end.unwrap_or(timeline.measure_from);
        let are_all_back = self.outage_end.is_some() && self.absent.is_empty() && self.opening == 0;
        match self.window_start {
            None if now >= busy_from => {
                self.window_start = Some((now, self.idle_time));
            }
            Some((started_at, idle_time))
                if (now >= timeline.measure_until || are_all_back) && !self.is_window_over =>
            {
                self.is_window_over = true;
                let idle_share = (self.idle_time - idle_time) as f64 / (now - started_at) as f64;
                self.statistics.thread_busy_shares.push(1.0 - idle_share);
            }
            _ => {}
        }
    }

    fn report_progress(&mut self) {
        let (expected, delivered) = self.reported;
        let statistics = &self.statistics;
        self.reported = (statistics.expected, statistics.measured_delivered);
        let (new_expected, new_delivered) =
            (self.reported.0 - expected, self.reported.1 - delivered);
        if new_expected > 0 {
            let shared = &self.shared.expected;
            shared.fetch_add(new_expected, Ordering::Relaxed);
        }
        if new_delivered > 0 {
            let shared = &self.shared.measured_delivered;
            shared.fetch_add(new_delivered, Ordering::Relaxed);
        }
        let is_finished = self.timeline.is_some() && self.turns() == (None, None);
        if is_finished && !self.is_finished {
            self.is_finished = true;
            // After the number of expected deliveries, which is then final.
            self.shared.finished.fetch_add(1, Ordering::Release);
        }
    }

    fn time_to_wait(&self) -> Duration {
        if self.turns() != (None, None) {
            Duration::ZERO
        } else {
            LONGEST_WAIT
        }
    }

    fn turns(&self) -> (Option<Turn>, Option<Turn>) {
        (self.actions.turn, self.presence_reads.turn)
    }

    fn take_due_turns(&mut self) {
        if let Some(timeline) = self.timeline {
            self.take_due_actions(timeline);
            self.read_presence_when_due(timeline);
        }
    }

    fn take_due_actions(&mut self, timeline: Timeline) {
        for _ in 0..MOST_SENDS {
            let Some(turn) = self.actions.turn else {
                return;
            };
            let due_at = timeline.start + turn.due_after;
            let now = self.shared.now();
            if due_at > now {
                return;
            }
            let stamp = Stamp {
                due_at,
                number: turn.number,
            };
            let is_measured = timeline.is_measured(due_at);
            let expected = match self.options.plan.action {
                Action::PublishThroughApi => {
                    let Some(key) = self.free_api_connections.pop() else {
                        return;
                    };
                    let request = Request {
                        method: Method::Publish(stamp),
                        since: now,
                        is_measured,
                    };
                    let channel = turn.number % self.options.plan.channels;
                    let is_sent = self.ask_api(key, channel, request);
                    is_sent.then(|| self.options.plan.subscribers_per_channel())
                }
                Action::PublishAsSubscriber => self.publish_as_subscriber(turn.sender, stamp),
                Action::ChangeSubscription => self.change_subscription(turn, due_at, is_measured),
                Action::ChangeActivity(style) => self.change_activity(turn, style, timeline.start),
            };
            if let Some(expected) = expected
                && is_measured
            {
                self.statistics.measured_sent += 1;
                self.statistics.expected += expected;
                self.statistics.schedule_delay.record(now - due_at);
            }
            self.actions.go_on_after(turn);
        }
    }

    /// Asks for all who are in a channel and for their number in turns.
    fn read_presence_when_due(&mut self, timeline: Timeline) {
        for _ in 0..MOST_SENDS {
            let Some(turn) = self.presence_reads.turn else {
                return;
            };
            let due_at = timeline.start + turn.due_after;
            if due_at > self.shared.now() {
                return;
            }
            let Some(key) = self.free_api_connections.pop() else {
                return;
            };
            let channel = turn.number / 2 % self.options.plan.channels;
            let request = Request {
                method: if turn.number.is_multiple_of(2) {
                    Method::Presence
                } else {
                    Method::PresenceStats
                },
                since: due_at,
                is_measured: timeline.is_measured(due_at),
            };
            self.ask_api(key, channel, request);
            self.presence_reads.go_on_after(turn);
        }
    }
}
