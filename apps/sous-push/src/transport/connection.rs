//! What all connections have in common, whatever they speak: they take jobs while they have room, hand
//! all finished ones over at once, and give every job back when they end.

use std::{
    borrow::Cow,
    mem,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    task::{Context, Poll, Waker, ready},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{
    FutureExt, StreamExt, future::poll_fn, stream::FuturesUnordered, task::AtomicWaker,
};
use http::Response;
use tokio::{
    sync::Notify,
    task::yield_now,
    time::{Instant, sleep, timeout},
};
use tokio_util::task::AbortOnDropHandle;

use super::{
    Answer, ConnectionState, MAX_ANSWER_BYTES, PushRequest, SendError, Target, TargetHandle, Work,
};
use crate::locks;

/// A request without an answer after this time has none.
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the other side may take to show that it is still there.
pub(super) const PONG_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection that was not used for this time closes, or is checked when it stays.
pub(super) const IDLE_TIME: Duration = Duration::from_hours(1);
/// Half of the streams that HTTP/2 has numbers for. Tests cannot send so many.
pub(super) const MAX_REQUESTS: u32 = if cfg!(test) { 1 << 12 } else { 1 << 29 };
/// The time to say goodbye.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Jobs that are taken at once.
const BATCH: usize = 64;
/// The same for endpoints of devices. Their requests are encrypted, which takes 34 us for each, so a
/// larger batch would hold up the answers that arrive meanwhile.
const BATCH_FROM_DEVICE: usize = 8;

/// Why a connection ended.
pub(super) struct Ending {
    /// One of a few words, for the metrics.
    pub reason: &'static str,
    /// For the log.
    pub text: Cow<'static, str>,
}

impl Ending {
    pub const UNUSED: Self = Self::new("unused", "it was not needed any more");
    pub const CLOSED: Self = Self::new("closed", "the server closed it");
    pub const BROKEN: Self = Self::new("broken", "the connection broke");

    pub const fn new(reason: &'static str, text: &'static str) -> Self {
        Self {
            reason,
            text: Cow::Borrowed(text),
        }
    }
}

/// The task that reads and writes. It ends with the connection.
pub(super) type Driver = AbortOnDropHandle<Ending>;

/// What HTTP/2 and HTTP/1.1 do differently.
pub(super) trait Protocol: Send + 'static {
    /// Waits for the head of an answer.
    type Head: Future<Output = Result<Response<Self::Body>, SendError>> + Send + Unpin;
    type Body: AnswerBody;

    /// Whether another request can be sent. After an error none ever can.
    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Ending>>;

    /// The requests that may be in flight now.
    fn limit(&self) -> usize;

    /// How many of them are only for urgent jobs.
    fn reserve(&self, limit: usize, target: ConnectionState) -> usize;

    fn send(&mut self, request: PushRequest) -> Result<Self::Head, SendError>;

    /// Asks the other side whether it is still there. `false` when the protocol cannot ask.
    fn ping(&mut self) -> bool;

    fn poll_pong(&mut self, context: &mut Context<'_>) -> Poll<()>;
}

pub(super) trait AnswerBody: Send + Unpin {
    fn poll_chunk(&mut self, context: &mut Context<'_>) -> Poll<Option<Result<Bytes, ()>>>;
}

/// What a pool and one of its connections tell each other.
#[derive(Default)]
pub(super) struct Link {
    is_ending: AtomicBool,
    has_news: AtomicBool,
    connection: AtomicWaker,
    report: Mutex<Report>,
    pool: Arc<Notify>,
}

/// What a connection tells its pool.
#[derive(Clone, Copy, Default)]
pub(super) struct Report {
    /// Since when it has had no room for jobs that are not urgent.
    pub full_since: Option<Instant>,
    pub has_answered: bool,
    /// It was not used for [`IDLE_TIME`].
    pub is_idle: bool,
    /// It has used so many stream numbers that it should be replaced.
    pub is_worn: bool,
    /// The server lets it take nothing more.
    pub has_left: bool,
    /// Whether requests were in flight then.
    pub left_in_use: bool,
}

impl Link {
    /// Reports go to `pool`.
    pub fn new(pool: Arc<Notify>) -> Self {
        Self {
            pool,
            ..Self::default()
        }
    }

    /// Tells the connection to take nothing more, and to end when nothing is in flight.
    pub fn end(&self) {
        self.is_ending.store(true, Relaxed);
        self.wake();
    }

    /// Makes the connection look at everything again.
    pub fn wake(&self) {
        self.has_news.store(true, Relaxed);
        self.connection.wake();
    }

    pub fn report(&self) -> MutexGuard<'_, Report> {
        locks::lock(&self.report)
    }

    fn tell(&self, change: impl FnOnce(&mut Report)) {
        change(&mut self.report());
        self.pool.notify_one();
    }

    async fn news(&self) {
        poll_fn(|context| {
            self.connection.register(context.waker());
            if self.has_news.swap(false, Relaxed) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// What a connection works with.
pub(super) struct Connection<W> {
    pub work: Arc<W>,
    pub target: Arc<Target>,
    pub handle: TargetHandle,
    pub link: Arc<Link>,
}

impl<W: Work> Connection<W> {
    /// Works until the connection has ended, or has to end. Every job that it took is done then, also
    /// when this future is dropped.
    pub async fn run<P: Protocol>(self, protocol: P, mut driver: Driver) -> Ending {
        let work = Arc::clone(&self.work);
        let mut worker = Worker::new(self, protocol);
        let mut timer = pin!(sleep(IDLE_TIME));
        let ending = loop {
            let now = Instant::now();
            let room = worker.fill(now);
            worker.jobs.hand_over();
            let is_in_use = !worker.jobs.in_flight.is_empty();
            if let Some(ending) = worker.ending.take_if(|_| !is_in_use) {
                break ending;
            }
            if is_in_use && timer.deadline() > now + REQUEST_TIMEOUT {
                timer.as_mut().reset(now + REQUEST_TIMEOUT);
            }

            let is_blocked = room == Room::Unknown || worker.is_pong_due;
            tokio::select! {
                biased;
                () = worker.jobs.answers() => worker.note_answers(),
                () = worker.link.news() => {}
                ending = &mut driver => {
                    // The answers that arrived just before.
                    let _ = worker.jobs.answers().now_or_never();
                    break ending.unwrap_or(Ending::new("failed", "its task failed"));
                }
                () = unblocked(&mut worker.protocol, worker.is_pong_due), if is_blocked => {
                    worker.is_pong_due = false;
                }
                () = yield_now(), if room == Room::More => {}
                () = work.wanted(room == Room::OnlyUrgent),
                    if matches!(room, Room::Some | Room::OnlyUrgent) => {}
                () = timer.as_mut() => {
                    if worker.is_dead() {
                        break Ending::new("no_pong", "the server did not answer a PING");
                    }
                    worker.check_times();
                    timer.as_mut().reset(worker.next_check());
                }
            }
            worker.jobs.hand_over();
        };
        let is_closing = !driver.is_finished() && !worker.is_pong_due;
        drop(worker);
        if is_closing {
            // Without a user the driver closes the connection in the way of its protocol.
            let _ = timeout(CLOSE_TIMEOUT, &mut driver).await;
        }
        ending
    }
}

async fn unblocked<P: Protocol>(protocol: &mut P, is_pong_due: bool) {
    poll_fn(|context| {
        if is_pong_due {
            protocol.poll_pong(context)
        } else {
            protocol.poll_ready(context).map(drop)
        }
    })
    .await;
}

/// What a connection can take after it was filled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Room {
    None,
    OnlyUrgent,
    Some,
    /// There is room, and probably also work, because a whole batch was there.
    More,
    /// The protocol tells later whether it is ready.
    Unknown,
}

struct Worker<P: Protocol, W: Work> {
    protocol: P,
    link: Arc<Link>,
    jobs: Jobs<P, W>,
    batch: usize,
    starts_with_one: bool,
    has_answered: bool,
    is_full: bool,
    requests: u32,
    used_at: Instant,
    pinged_at: Option<Instant>,
    is_pong_due: bool,
    /// Set when it takes nothing more.
    ending: Option<Ending>,
}

impl<P: Protocol, W: Work> Worker<P, W> {
    fn new(connection: Connection<W>, protocol: P) -> Self {
        let Connection {
            work,
            target,
            handle,
            link,
        } = connection;
        Self {
            protocol,
            link,
            jobs: Jobs::new(work, handle),
            batch: if target.is_from_device {
                BATCH_FROM_DEVICE
            } else {
                BATCH
            },
            starts_with_one: target.limits.starts_with_one,
            has_answered: false,
            is_full: false,
            requests: 0,
            used_at: Instant::now(),
            pinged_at: None,
            is_pong_due: false,
            ending: None,
        }
    }

    /// Takes and sends a batch of jobs.
    fn fill(&mut self, now: Instant) -> Room {
        if self.link.is_ending.load(Relaxed) {
            self.ending.get_or_insert(Ending::UNUSED);
        }
        if self.ending.is_some() {
            return Room::None;
        }
        if self.is_pong_due {
            // Jobs would go to a server that may be gone. The pool opens another connection for them.
            self.set_full(true, now);
            return Room::None;
        }
        let mut context = Context::from_waker(Waker::noop());
        match self.protocol.poll_ready(&mut context) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(ending)) => {
                self.leave(ending);
                return Room::None;
            }
            Poll::Pending => return Room::Unknown,
        }

        let limit = if self.starts_with_one && !self.has_answered {
            self.protocol.limit().min(1)
        } else {
            self.protocol.limit()
        };
        let free = limit.saturating_sub(self.jobs.in_flight.len());
        let reserve = self.protocol.reserve(limit, self.jobs.handle.state());
        let asked = free.min(self.batch);
        let for_all = free.saturating_sub(reserve).min(asked);
        let taken = self.jobs.take(asked, asked - for_all);
        if taken > 0 {
            self.jobs.send_all(&mut self.protocol, now);
            self.used_at = now;
            self.count(taken);
        }

        let free = limit.saturating_sub(self.jobs.in_flight.len());
        let took_all_it_could = taken == asked;
        self.set_full(free <= reserve || took_all_it_could, now);
        match free {
            0 => Room::None,
            _ if took_all_it_could => Room::More,
            _ if free <= reserve => Room::OnlyUrgent,
            _ => Room::Some,
        }
    }

    fn leave(&mut self, ending: Ending) {
        let is_in_use = !self.jobs.in_flight.is_empty();
        self.link.tell(|report| {
            report.has_left = true;
            report.left_in_use = is_in_use;
        });
        self.ending = Some(ending);
    }

    fn count(&mut self, requests: usize) {
        let was_worn = self.requests >= MAX_REQUESTS;
        self.requests += u32::try_from(requests).expect("a batch is small");
        if !was_worn && self.requests >= MAX_REQUESTS {
            self.link.tell(|report| report.is_worn = true);
        }
    }

    /// Before its first answer a connection is only new, and another one would not be faster.
    fn set_full(&mut self, is_full: bool, now: Instant) {
        let is_full = is_full && self.has_answered;
        if is_full == mem::replace(&mut self.is_full, is_full) {
            return;
        }
        if is_full {
            self.link.tell(|report| report.full_since = Some(now));
        } else {
            self.link.report().full_since = None;
        }
    }

    fn note_answers(&mut self) {
        if !self.has_answered && self.jobs.finished.iter().any(|(_, result)| result.is_ok()) {
            self.has_answered = true;
            self.link.tell(|report| report.has_answered = true);
        }
    }

    fn is_dead(&self) -> bool {
        let pinged_at = self.pinged_at.filter(|_| self.is_pong_due);
        pinged_at.is_some_and(|pinged_at| pinged_at + PONG_TIMEOUT <= Instant::now())
    }

    /// Gives up requests that wait for too long, and asks a silent server whether it is still there.
    fn check_times(&mut self) {
        let now = Instant::now();
        let has_given_up = self.jobs.give_up(now);
        let is_idle = self.jobs.in_flight.is_empty() && self.used_at + IDLE_TIME <= now;
        if is_idle {
            self.used_at = now;
            self.link.tell(|report| report.is_idle = true);
        }
        let was_pinged = self
            .pinged_at
            .is_some_and(|pinged_at| now < pinged_at + REQUEST_TIMEOUT);
        if (has_given_up || is_idle) && !was_pinged && self.protocol.ping() {
            self.pinged_at = Some(now);
            self.is_pong_due = true;
        }
    }

    /// When there is something to check, if nothing happens before.
    fn next_check(&self) -> Instant {
        let sent_at = self.jobs.in_flight.iter().map(|request| request.sent_at);
        let next = match sent_at.min() {
            Some(oldest) => oldest + REQUEST_TIMEOUT,
            None => self.used_at + IDLE_TIME,
        };
        let pinged_at = self.pinged_at.filter(|_| self.is_pong_due);
        pinged_at.map_or(next, |pinged_at| next.min(pinged_at + PONG_TIMEOUT))
    }
}

/// The jobs of a connection. What was taken goes back when this is dropped, so also after a panic and
/// when the task is aborted.
struct Jobs<P: Protocol, W: Work> {
    work: Arc<W>,
    handle: TargetHandle,
    /// Taken and not sent, the first one at the end.
    unsent: Vec<W::Job>,
    in_flight: FuturesUnordered<InFlight<P, W::Job>>,
    finished: Vec<(W::Job, Result<Answer, SendError>)>,
    /// What `handle` knows of those in flight.
    counted: usize,
}

impl<P: Protocol, W: Work> Jobs<P, W> {
    fn new(work: Arc<W>, handle: TargetHandle) -> Self {
        handle.0.connections.fetch_add(1, Relaxed);
        Self {
            work,
            handle,
            unsent: Vec::new(),
            in_flight: FuturesUnordered::new(),
            finished: Vec::new(),
            counted: 0,
        }
    }

    fn take(&mut self, free: usize, reserve: usize) -> usize {
        if free > 0 {
            self.work.take(free, reserve, &mut self.unsent);
        }
        self.unsent.len()
    }

    fn send_all(&mut self, protocol: &mut P, sent_at: Instant) {
        self.unsent.reverse();
        while let Some(job) = self.unsent.last_mut() {
            // The job stays in the list meanwhile, because this can panic.
            let request = self.work.request(job);
            let sent = request
                .map_err(SendError::Refused)
                .and_then(|request| protocol.send(request));
            let job = self.unsent.pop().expect("it was there");
            match sent {
                Ok(head) => self.in_flight.push(InFlight {
                    job: Some(job),
                    sent_at,
                    head,
                    answer: None,
                }),
                Err(error) => {
                    let has_ended = error == SendError::NotProcessed;
                    self.finished.push((job, Err(error)));
                    if has_ended {
                        self.return_unsent();
                    }
                }
            }
        }
    }

    fn return_unsent(&mut self) {
        let unsent = self.unsent.drain(..).rev();
        let returned = unsent.map(|job| (job, Err(SendError::NotProcessed)));
        self.finished.extend(returned);
    }

    /// Waits for an answer, and collects all that are there.
    async fn answers(&mut self) {
        poll_fn(|context| {
            let before = self.finished.len();
            while let Poll::Ready(Some(result)) = self.in_flight.poll_next_unpin(context) {
                self.finished.push(result);
            }
            if self.finished.len() > before {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    /// Ends the requests that were sent too long ago. `true` when there were some.
    fn give_up(&mut self, now: Instant) -> bool {
        let is_late = |sent_at: Instant| sent_at + REQUEST_TIMEOUT <= now;
        let has_late = self
            .in_flight
            .iter()
            .any(|request| is_late(request.sent_at));
        if has_late {
            for request in mem::take(&mut self.in_flight) {
                if is_late(request.sent_at) {
                    self.finished.extend(request.give_up());
                } else {
                    self.in_flight.push(request);
                }
            }
        }
        has_late
    }

    fn hand_over(&mut self) {
        let in_flight = self.in_flight.len();
        // Adds a negative difference too, because it wraps.
        let difference = in_flight.wrapping_sub(self.counted);
        if difference != 0 {
            self.handle.0.in_flight.fetch_add(difference, Relaxed);
            self.counted = in_flight;
        }
        if !self.finished.is_empty() {
            self.work.done(&mut self.finished);
        }
    }
}

impl<P: Protocol, W: Work> Drop for Jobs<P, W> {
    fn drop(&mut self) {
        self.return_unsent();
        let in_flight = mem::take(&mut self.in_flight).into_iter();
        self.finished
            .extend(in_flight.filter_map(InFlight::give_up));
        self.handle.0.connections.fetch_sub(1, Relaxed);
        self.hand_over();
    }
}

/// A job whose request was sent.
struct InFlight<P: Protocol, J> {
    /// `None` once it has the result.
    job: Option<J>,
    sent_at: Instant,
    head: P::Head,
    /// What was read of the answer.
    answer: Option<(Answer, P::Body)>,
}

/// Nothing in it is pinned.
impl<P: Protocol, J> Unpin for InFlight<P, J> {}

impl<P: Protocol, J> InFlight<P, J> {
    fn poll_answer(&mut self, context: &mut Context<'_>) -> Poll<Result<(), SendError>> {
        if self.answer.is_none() {
            let (head, body) = ready!(self.head.poll_unpin(context))?.into_parts();
            let answer = Answer {
                status: head.status,
                headers: head.headers,
                body: Bytes::new(),
            };
            self.answer = Some((answer, body));
        }
        let Some((answer, body)) = &mut self.answer else {
            return Poll::Ready(Ok(()));
        };
        while answer.body.len() < MAX_ANSWER_BYTES
            && let Some(Ok(chunk)) = ready!(body.poll_chunk(context))
        {
            answer.body = if answer.body.is_empty() {
                chunk
            } else {
                [answer.body.as_ref(), &chunk].concat().into()
            };
            answer.body.truncate(MAX_ANSWER_BYTES);
        }
        Poll::Ready(Ok(()))
    }

    /// The result as far as it is known. Once the head of the answer is there, the provider has
    /// decided, even if the rest never comes.
    fn give_up(mut self) -> Option<(J, Result<Answer, SendError>)> {
        self.end(Ok(()))
    }

    fn end(&mut self, result: Result<(), SendError>) -> Option<(J, Result<Answer, SendError>)> {
        let answer = self.answer.take().map(|(answer, _)| answer);
        let result = result.and_then(|()| answer.ok_or(SendError::NoAnswer));
        self.job.take().map(|job| (job, result))
    }
}

impl<P: Protocol, J> Future for InFlight<P, J> {
    type Output = (J, Result<Answer, SendError>);

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let result = ready!(self.poll_answer(context));
        self.end(result).map_or(Poll::Pending, Poll::Ready)
    }
}
