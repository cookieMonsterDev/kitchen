//! A thread of the generator: one event loop with its share of the connections and messages.

mod api;
mod clients;
mod socket;

use std::{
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
    http::PublishRequests,
    options::{Options, Publisher},
    payload::Stamp,
    protocol::Reader,
    schedule::{Schedule, Turn},
    statistics::{Received, Statistics},
};
use api::ApiConnection;
use clients::Connection;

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
    pub subscribed: AtomicU64,
    /// Connections that ended before they had subscribed.
    pub failed: AtomicU64,
    /// Threads that have sent all their messages.
    pub finished: AtomicU64,
    pub measured_sent: AtomicU64,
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
            measured_sent: AtomicU64::new(0),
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
    publish_requests: PublishRequests,
    connections: Slab<Connection>,
    /// The connections of the plan in their order.
    members: Vec<usize>,
    next_connection: u64,
    opening: u64,
    last_check: u64,
    api_connections: Vec<ApiConnection>,
    free_api_connections: Vec<usize>,
    schedule: Schedule,
    turn: Option<Turn>,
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
        let duration = options.warm_up + options.window;
        let senders = match options.plan.publisher {
            Publisher::HttpApi => options.threads.min(options.api_connections),
            Publisher::Subscribers => options.plan.connections,
        };
        let schedule = Schedule {
            rate: options.plan.rate,
            total: options.plan.rate * duration.as_secs(),
            senders,
            threads: options.threads,
            thread,
        };
        let mut worker = Self {
            poll,
            buffer: vec![0; BUFFER_LEN].into(),
            reader: Reader::new(options.encoding, options.payload_len),
            publish_requests: PublishRequests::new(
                options.address,
                &options.api_key,
                options.payload_len,
            ),
            connections: Slab::new(),
            members: Vec::new(),
            next_connection: thread,
            opening: 0,
            last_check: 0,
            api_connections: Vec::new(),
            free_api_connections: Vec::new(),
            schedule,
            turn: None,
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
        if plan.rate > 0 && plan.publisher == Publisher::HttpApi {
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
            let (round_start, turn) = (self.shared.now(), self.turn);
            self.follow_timeline();
            self.open_connections();
            self.close_stalled_connections();
            self.send_due_messages();
            self.report_progress();
            let wait_start = self.shared.now();
            match self.poll.poll(&mut events, Some(self.time_to_wait())) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => result?,
            }
            let had_work = !events.is_empty() || self.turn != turn;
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
                self.send_due_messages();
            }
        }
        Ok(self.statistics)
    }

    fn follow_timeline(&mut self) {
        let Some(timeline) = self.timeline else {
            if let Some(&timeline) = self.shared.timeline.get() {
                self.timeline = Some(timeline);
                if self.schedule.rate > 0 {
                    self.turn = self.schedule.first();
                    let messages = self.schedule.total.div_ceil(self.options.plan.channels);
                    for (_, connection) in &mut self.connections {
                        connection.received = Received::with_capacity(messages);
                    }
                }
            }
            return;
        };
        let now = self.shared.now();
        match self.window_start {
            None if now >= timeline.measure_from => {
                self.window_start = Some((now, self.idle_time));
            }
            Some((started_at, idle_time))
                if now >= timeline.measure_until && !self.is_window_over =>
            {
                self.is_window_over = true;
                let idle_share = (self.idle_time - idle_time) as f64 / (now - started_at) as f64;
                self.statistics.thread_busy_shares.push(1.0 - idle_share);
            }
            _ => {}
        }
    }

    fn report_progress(&mut self) {
        let (sent, delivered) = self.reported;
        let statistics = &self.statistics;
        self.reported = (statistics.measured_sent, statistics.measured_delivered);
        let (new_sent, new_delivered) = (self.reported.0 - sent, self.reported.1 - delivered);
        if new_sent > 0 {
            self.shared
                .measured_sent
                .fetch_add(new_sent, Ordering::Relaxed);
        }
        if new_delivered > 0 {
            let shared = &self.shared.measured_delivered;
            shared.fetch_add(new_delivered, Ordering::Relaxed);
        }
        let is_finished = self.timeline.is_some() && self.turn.is_none();
        if is_finished && !self.is_finished {
            self.is_finished = true;
            // After the number of sent messages, which is then final.
            self.shared.finished.fetch_add(1, Ordering::Release);
        }
    }

    fn time_to_wait(&self) -> Duration {
        if self.timeline.is_some() && self.turn.is_some() {
            Duration::ZERO
        } else {
            LONGEST_WAIT
        }
    }

    fn send_due_messages(&mut self) {
        let Some(timeline) = self.timeline else {
            return;
        };
        for _ in 0..MOST_SENDS {
            let Some(turn) = self.turn else {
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
            let is_sent = match self.options.plan.publisher {
                Publisher::HttpApi => {
                    let Some(key) = self.free_api_connections.pop() else {
                        return;
                    };
                    self.publish_through_api(key, stamp, now, is_measured)
                }
                Publisher::Subscribers => self.publish_as_subscriber(turn.sender, stamp),
            };
            if is_sent && is_measured {
                self.statistics.measured_sent += 1;
                self.statistics.schedule_delay.record(now - due_at);
            }
            self.turn = self.schedule.after(turn);
        }
    }
}
