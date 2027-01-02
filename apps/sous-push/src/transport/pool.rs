//! The connections of one target: when another one opens, when one is replaced, and how long to wait
//! after a failure.

use std::{mem, sync::Arc, time::Duration};

use futures_util::{
    FutureExt,
    future::{BoxFuture, OptionFuture},
};
use tokio::{
    sync::Notify,
    task::{AbortHandle, JoinError, JoinSet},
    time::{Instant, sleep_until},
};
use tracing::{debug, error};

use super::{
    Alpn, Connector, SendError, Target, TargetHandle, Work,
    connection::{Connection, Ending, Link},
    connector::{Dial, Http, Opened},
    h2, http1,
};
use crate::{rate::vary, shutdown::Shutdown};

/// How long all connections must be full before another one opens.
const GROWTH_DELAY: Duration = Duration::from_millis(100);
/// Apple asks for a new DNS query from time to time.
const MAX_AGE: Duration = Duration::from_hours(24);
/// A connection that ends within this time without one answer counts as a failure.
const PROOF_TIME: Duration = Duration::from_mins(1);
const FIRST_WAIT: Duration = Duration::from_secs(1);
const MAX_WAIT: Duration = Duration::from_mins(1);

/// Starts the task that opens the connections of a target. The first one opens when there is work.
/// After `shutdown.stop` it takes nothing more, and ends when nothing is in flight or at
/// `shutdown.abort`.
pub fn connect<W: Work>(
    work: Arc<W>,
    target: Target,
    connector: Connector,
    shutdown: Shutdown,
) -> TargetHandle {
    start(work, target, connector, shutdown)
}

pub(super) fn start<W: Work, D: Dial>(
    work: Arc<W>,
    target: Target,
    dial: D,
    shutdown: Shutdown,
) -> TargetHandle {
    let handle = TargetHandle::default();
    let pool = Pool {
        max_connections: target.limits.max_connections,
        work,
        target: Arc::new(target),
        dial: Arc::new(dial),
        handle: handle.clone(),
        reports: Arc::default(),
        opening: None,
        open: Vec::new(),
        tasks: JoinSet::new(),
        failures: 0,
        retry_at: None,
        is_missed: false,
    };
    tokio::spawn(pool.run(shutdown));
    handle
}

struct Pool<W: Work, D: Dial> {
    work: Arc<W>,
    target: Arc<Target>,
    dial: Arc<D>,
    handle: TargetHandle,
    /// Told when a connection has something to report.
    reports: Arc<Notify>,
    /// At most one at a time, because many new connections look like an attack to Apple.
    opening: Option<BoxFuture<'static, Opened<D::Stream>>>,
    /// Those that take jobs.
    open: Vec<Open>,
    /// Also those that only wait for their last answers.
    tasks: JoinSet<Ending>,
    max_connections: usize,
    /// Since the last connection that had an answer.
    failures: u32,
    retry_at: Option<Instant>,
    /// Whether the last connection left while it was in use, so that a new one opens without waiting
    /// for the next job.
    is_missed: bool,
}

struct Open {
    link: Arc<Link>,
    task: AbortHandle,
    opened_at: Instant,
    has_answered: bool,
}

/// What a pool does next, if nothing happens before.
enum Next {
    Open,
    OpenForWork,
    LookAgain(Instant),
    Wait,
}

impl<W: Work, D: Dial> Pool<W, D> {
    async fn run(mut self, shutdown: Shutdown) {
        loop {
            self.read_reports();
            let next = self.next();
            if matches!(next, Next::Open) {
                self.start_opening();
                continue;
            }
            let look_at = match next {
                Next::LookAgain(time) => Some(time),
                _ => None,
            };
            tokio::select! {
                biased;
                () = shutdown.stop.cancelled() => break,
                () = self.handle.0.closed.cancelled() => break,
                () = self.handle.0.reopen.notified() => self.end_all(),
                Some(ended) = self.tasks.join_next() => self.note_ended(ended),
                Some(opened) = OptionFuture::from(self.opening.as_mut()) => self.note_opened(opened),
                () = self.reports.notified() => {}
                () = self.work.wanted(false), if matches!(next, Next::OpenForWork) => self.start_opening(),
                Some(()) = OptionFuture::from(look_at.map(sleep_until)) => {}
            }
        }
        self.opening = None;
        self.end_all();
        tokio::select! {
            () = async {
                while let Some(ended) = self.tasks.join_next().await {
                    self.log_end(ended);
                }
            } => {}
            // The connections give their jobs back when they are dropped.
            () = shutdown.abort.cancelled() => self.tasks.shutdown().await,
        }
    }

    fn next(&self) -> Next {
        if self.opening.is_some() {
            return Next::Wait;
        }
        let now = Instant::now();
        let next = self.next_without_failures(now);
        match (next, self.retry_at) {
            (Next::LookAgain(time), Some(retry_at)) => Next::LookAgain(time.max(retry_at)),
            (Next::Open | Next::OpenForWork, Some(retry_at)) if now < retry_at => {
                Next::LookAgain(retry_at)
            }
            (next, _) => next,
        }
    }

    fn next_without_failures(&self, now: Instant) -> Next {
        let Some(oldest) = self.open.iter().map(|open| open.opened_at).min() else {
            return if self.is_missed {
                Next::Open
            } else {
                Next::OpenForWork
            };
        };
        if self.worn_out(now).is_some() {
            return Next::Open;
        }
        let too_old_at = oldest + MAX_AGE;
        let Some(full_since) = self.full_since() else {
            return Next::LookAgain(too_old_at);
        };
        if now < full_since + GROWTH_DELAY {
            return Next::LookAgain(full_since + GROWTH_DELAY);
        }
        if self.work.wanted(false).now_or_never().is_some() {
            return Next::Open;
        }
        Next::LookAgain(now + GROWTH_DELAY)
    }

    /// The position of a connection that has to be replaced.
    fn worn_out(&self, now: Instant) -> Option<usize> {
        self.open
            .iter()
            .position(|open| open.opened_at + MAX_AGE <= now || open.link.report().is_worn)
    }

    /// Since when no connection has had room, if another one may open.
    fn full_since(&self) -> Option<Instant> {
        if self.open.len() >= self.max_connections {
            return None;
        }
        let since = self.open.iter().map(|open| open.link.report().full_since);
        since.reduce(|one, other| one.zip(other).map(|(one, other)| one.max(other)))?
    }

    fn start_opening(&mut self) {
        self.is_missed = false;
        let (dial, target) = (Arc::clone(&self.dial), Arc::clone(&self.target));
        self.opening = Some(async move { dial.open(&target).await }.boxed());
    }

    fn note_opened(&mut self, opened: Opened<D::Stream>) {
        self.opening = None;
        let (stream, http) = match opened {
            Ok(opened) => opened,
            Err(error) => return self.fail(error),
        };
        // The new one is there, so the old one can go.
        if let Some(position) = self.worn_out(Instant::now()) {
            self.open.swap_remove(position).link.end();
        }
        let link = Arc::new(Link::new(Arc::clone(&self.reports)));
        let connection = Connection {
            work: Arc::clone(&self.work),
            target: Arc::clone(&self.target),
            handle: self.handle.clone(),
            link: Arc::clone(&link),
        };
        let task = match http {
            Http::Two => {
                self.max_connections = self.target.limits.max_connections;
                self.tasks.spawn(h2::run(stream, connection))
            }
            Http::One => {
                let max = max_http1_connections(&self.target);
                self.max_connections = max;
                self.tasks.spawn(http1::run(stream, connection, max))
            }
        };
        self.open.push(Open {
            link,
            task,
            opened_at: Instant::now(),
            has_answered: false,
        });
    }

    /// Lets go of the connections that take nothing more or are not needed.
    fn read_reports(&mut self) {
        let mut position = 0;
        while position < self.open.len() {
            // One connection to a fixed host stays open, so that the next message need not wait.
            let may_close = self.target.is_from_device || self.open.len() > 1;
            let open = &mut self.open[position];
            let report = *open.link.report();
            if report.has_answered && !mem::replace(&mut open.has_answered, true) {
                self.failures = 0;
                self.retry_at = None;
            }
            let has_ended = open.task.is_finished() || report.has_left;
            let is_spare = report.is_idle && may_close;
            if !has_ended && !is_spare {
                open.link.report().is_idle = false;
                position += 1;
                continue;
            }
            let open = self.open.swap_remove(position);
            if !has_ended {
                open.link.end();
            } else if report.has_answered || open.opened_at.elapsed() >= PROOF_TIME {
                self.failures = 0;
                self.retry_at = None;
                self.is_missed = report.left_in_use && self.open.is_empty();
            } else {
                self.fail(SendError::Unreachable(
                    "the server ended the connection without an answer",
                ));
            }
        }
    }

    /// Waits longer after each failure. While other connections work, nobody has to know.
    fn fail(&mut self, error: SendError) {
        let factor = 1_u32.checked_shl(self.failures).unwrap_or(u32::MAX);
        let wait = vary(FIRST_WAIT.saturating_mul(factor).min(MAX_WAIT));
        let retry_at = Instant::now() + wait;
        self.failures += 1;
        self.retry_at = Some(retry_at);
        let key = &self.target.key;
        debug!(app = %key.app, provider = key.provider.name(), ?error, "no connection");
        if self.open.is_empty() {
            self.work.unreachable(error, retry_at);
        }
    }

    /// The place of the connection is free. One that takes only urgent jobs does not look for that.
    fn note_ended(&self, ended: Result<Ending, JoinError>) {
        self.log_end(ended);
        for open in &self.open {
            open.link.wake();
        }
    }

    fn end_all(&mut self) {
        for open in self.open.drain(..) {
            open.link.end();
        }
    }

    fn log_end(&self, ended: Result<Ending, JoinError>) {
        let key = &self.target.key;
        let (app, provider) = (&key.app, key.provider.name());
        match ended {
            Ok(Ending { reason, text }) => {
                self.work.closed(reason);
                debug!(%app, provider, reason = %text, "a connection ended");
            }
            // Its text can quote a request.
            Err(_) => {
                self.work.closed("failed");
                error!(%app, provider, "the task of a connection failed");
            }
        }
    }
}

/// Preserves configured limits for HTTP/1.1-native providers, fixed-host providers, and untrusted
/// stranger targets; only known browser Web Push services falling back from HTTP/2 expand to
/// [`http1::MAX_CONNECTIONS`].
fn max_http1_connections(target: &Target) -> usize {
    if target.alpn == Alpn::Http1 || target.is_stranger() || !target.is_from_device {
        target.limits.max_connections
    } else {
        target.limits.max_connections.max(http1::MAX_CONNECTIONS)
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use tokio::time::sleep;

    use super::*;
    use crate::{
        model::ProviderKind,
        transport::{
            ConnectionState,
            connection::{IDLE_TIME, MAX_REQUESTS},
            testing::{H2Server, INTERNAL_ERROR, MOMENT, NO_ERROR, Setup, TestWork, target},
        },
    };

    const DOWN: SendError = SendError::Unreachable("down");

    #[tokio::test(start_paused = true)]
    async fn opens_the_first_connection_only_for_work() {
        let work = TestWork::new([]);
        let mut setup = Setup::h2(&work);
        sleep(Duration::from_secs(60)).await;
        assert!(!setup.has_opened().await);
        assert_eq!(setup.handle.state(), ConnectionState::default());
        work.add([1]);
        let server = H2Server::start(setup.accept().await, None).await;
        tokio::spawn(server.serve());
        work.wait_for(1).await;
        work.add(2..100);
        work.wait_for(99).await;
        assert!(!setup.has_opened().await);
        let idle = ConnectionState {
            connections: 1,
            in_flight: 0,
        };
        assert_eq!(setup.handle.state(), idle);
    }

    #[tokio::test(start_paused = true)]
    async fn opens_more_connections_while_all_are_full_and_jobs_wait() {
        let work = TestWork::new(0..1000);
        let mut setup = Setup::h2(&work);
        let mut servers = Vec::new();
        for count in 1..=3 {
            let mut server = H2Server::start(setup.accept().await, Some(100)).await;
            assert_eq!(server.requests().await.len(), 90);
            let start = Instant::now();
            // It counts only when it has had an answer.
            assert!(!setup.has_opened().await);
            server.answer(1, 200, "").await;
            assert_eq!(server.requests().await.len(), 1);
            servers.push(server);
            if count < 3 {
                while !setup.has_opened().await {}
                let took = start.elapsed();
                assert!((GROWTH_DELAY..GROWTH_DELAY * 2).contains(&took), "{took:?}");
            }
        }
        sleep(Duration::from_secs(5)).await;
        assert!(!setup.has_opened().await, "three are allowed");
        let state = setup.handle.state();
        assert_eq!((state.connections, state.in_flight), (3, 270));
    }

    #[tokio::test(start_paused = true)]
    async fn opens_no_more_connections_without_jobs_that_wait() {
        let work = TestWork::new(0..91);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, Some(100)).await;
        assert_eq!(server.requests().await.len(), 90);
        server.answer(1, 200, "").await;
        assert_eq!(server.requests().await.len(), 1);
        sleep(GROWTH_DELAY * 20).await;
        assert!(!setup.has_opened().await);

        // They wait, but not for long enough.
        work.add(100..105);
        sleep(GROWTH_DELAY / 2).await;
        for stream in 0..20 {
            server.answer(stream * 2 + 3, 200, "").await;
        }
        assert_eq!(server.requests().await.len(), 5);
        sleep(GROWTH_DELAY * 20).await;
        assert!(!setup.has_opened().await);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_longer_after_each_failure_and_tells_until_when() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        setup.set_down(true);
        let start = Instant::now();
        sleep(Duration::from_mins(10)).await;
        let failures = work.unreachable();
        let mut tried_at = start;
        for (number, (error, retry_at)) in failures.iter().enumerate() {
            assert_eq!(*error, DOWN);
            let expected = 2_f64.powi(number.try_into().unwrap()).min(60.0);
            let wait = (*retry_at - tried_at).as_secs_f64() / expected;
            assert!((0.89..=1.11).contains(&wait), "{number}: {wait}");
            tried_at = *retry_at;
        }
        assert!((13..=17).contains(&failures.len()), "{}", failures.len());

        setup.set_down(false);
        let server = H2Server::start(setup.accept().await, None).await;
        tokio::spawn(server.serve());
        work.wait_for(1).await;
        assert_eq!(work.unreachable().len(), failures.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_ends_connections_without_an_answer_is_a_failure() {
        let work = TestWork::new([0]);
        work.send_again();
        let mut setup = Setup::h2(&work);
        let start = Instant::now();
        for _ in 0..3 {
            let mut server = H2Server::start(setup.accept().await, None).await;
            assert_eq!(server.request().await, Some((1, 0)));
            server.go_away(0, NO_ERROR, "").await;
        }
        // 1 s and 2 s, each up to a tenth shorter.
        assert!(start.elapsed() >= Duration::from_millis(2700));
        assert_eq!(work.unreachable().len(), 2);
        let server = H2Server::start(setup.accept().await, None).await;
        tokio::spawn(server.serve());
        work.wait_for(1).await;

        // After a success it starts from the beginning.
        setup.handle.reopen();
        setup.set_down(true);
        sleep(MOMENT).await;
        let start = Instant::now();
        work.add([1]);
        sleep(MOMENT).await;
        let (error, retry_at) = work.unreachable().pop().unwrap();
        assert_eq!(error, DOWN);
        assert!(retry_at - start < Duration::from_millis(1200));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_stays_quiet_while_another_connection_works() {
        let work = TestWork::new(0..500);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, Some(10)).await;
        server.requests().await;
        server.answer(1, 200, "").await;
        setup.set_down(true);
        sleep(Duration::from_secs(20)).await;
        assert!(work.unreachable().is_empty());

        // The last connection worked, so the next one need not wait for the time of the others.
        drop(server);
        setup.set_down(false);
        let start = Instant::now();
        setup.accept().await;
        assert!(start.elapsed() < Duration::from_millis(10));
    }

    #[tokio::test(start_paused = true)]
    async fn replaces_a_connection_after_a_day_without_a_gap() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        let mut first = H2Server::start(setup.accept().await, None).await;
        let start = Instant::now();
        assert_eq!(first.request().await, Some((1, 0)));
        first.answer(1, 200, "").await;
        // It is used now and then, so it does not become idle.
        for number in 1..=24 {
            sleep(IDLE_TIME - Duration::from_mins(1)).await;
            work.add([number]);
            let (stream, job) = first.request().await.unwrap();
            assert_eq!(job, number);
            first.answer(stream, 200, "").await;
        }
        setup.set_down(true);
        sleep(MAX_AGE - start.elapsed() + Duration::from_secs(5)).await;
        // The new one cannot open, so the old one goes on.
        work.add([25]);
        let (stream, _) = first.request().await.unwrap();

        setup.set_down(false);
        let mut second = H2Server::start(setup.accept().await, None).await;
        assert!(start.elapsed() > MAX_AGE);
        sleep(MOMENT).await;
        work.add([26]);
        assert_eq!(second.request().await, Some((1, 26)));
        assert!(work.unreachable().is_empty());
        first.answer(stream, 200, "").await;
        assert_eq!(work.wait_for(26).await[&25], Ok((200, Bytes::new())));
        assert_eq!(first.request().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn replaces_a_connection_before_its_stream_numbers_run_out() {
        let work = TestWork::new(0..MAX_REQUESTS);
        let mut setup = Setup::h2(&work);
        let first = H2Server::start(setup.accept().await, None).await;
        let first = tokio::spawn(first.serve());
        work.wait_for(MAX_REQUESTS as usize).await;
        let mut second = H2Server::start(setup.accept().await, None).await;
        sleep(MOMENT).await;
        work.add([MAX_REQUESTS]);
        assert_eq!(second.request().await, Some((1, MAX_REQUESTS)));
        let jobs = first.await.unwrap();
        assert_eq!(jobs.len(), MAX_REQUESTS as usize);
        assert_eq!(setup.handle.state().connections, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_one_idle_connection_to_a_fixed_host_and_none_to_one_of_a_device() {
        for (provider, kept) in [(ProviderKind::Fcm, 1), (ProviderKind::WebPush, 0)] {
            let work = TestWork::new(0..500);
            let mut setup = Setup::new(&work, target(provider, "push.example"), Http::Two);
            let mut first = H2Server::start(setup.accept().await, Some(100)).await;
            first.requests().await;
            first.answer(1, 200, "").await;
            let second = H2Server::start(setup.accept().await, Some(100)).await;
            tokio::spawn(first.serve());
            tokio::spawn(second.serve());
            // The first 89 requests are not answered.
            work.wait_for(500).await;
            assert_eq!(setup.handle.state().connections, 2);
            sleep(IDLE_TIME - Duration::from_mins(1)).await;
            assert_eq!(setup.handle.state().connections, 2);
            sleep(Duration::from_mins(2)).await;
            assert_eq!(setup.handle.state().connections, kept, "{provider:?}");
            sleep(IDLE_TIME * 3).await;
            assert_eq!(setup.handle.state().connections, kept, "{provider:?}");
            assert!(work.unreachable().is_empty() && !setup.has_opened().await);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn asks_an_idle_server_each_hour_whether_it_is_there() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, None).await;
        assert_eq!(server.request().await, Some((1, 0)));
        server.answer(1, 200, "").await;
        for hours in 1..4 {
            let _ = tokio::time::timeout(IDLE_TIME + MOMENT, server.request()).await;
            assert_eq!(server.pings, hours);
        }
        // One that is gone is noticed before the next job.
        server.answers_pings = false;
        assert_eq!(server.request().await, None);
        assert_eq!(setup.handle.state().connections, 0);
        assert_eq!(work.closed(), ["no_pong"]);
    }

    #[tokio::test(start_paused = true)]
    async fn tells_why_each_connection_ended() {
        let work = TestWork::new([0]);
        let mut setup = Setup::h2(&work);
        for (job, reason) in (1..).zip(["goaway", "closed", "unused"]) {
            let mut server = H2Server::start(setup.accept().await, None).await;
            assert_eq!(server.request().await, Some((1, job - 1)));
            server.answer(1, 200, "").await;
            work.wait_for(job as usize).await;
            match reason {
                "goaway" => server.go_away(1, INTERNAL_ERROR, "").await,
                "closed" => {}
                _ => setup.handle.reopen(),
            }
            sleep(MOMENT).await;
            drop(server);
            sleep(MOMENT).await;
            assert_eq!(work.closed().last(), Some(&reason), "{:?}", work.closed());
            work.add([job]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reopens_all_connections_when_asked() {
        let work = TestWork::new([0, 1]);
        let mut setup = Setup::h2(&work);
        let mut first = H2Server::start(setup.accept().await, None).await;
        assert_eq!(first.requests().await.len(), 2);
        first.answer(1, 403, "").await;
        work.wait_for(1).await;
        setup.handle.reopen();
        assert!(!setup.has_opened().await, "nothing waits");
        work.add([2]);
        let mut second = H2Server::start(setup.accept().await, None).await;
        assert_eq!(second.request().await, Some((1, 2)));
        assert!(first.requests().await.is_empty());
        first.answer(3, 200, "").await;
        assert_eq!(first.request().await, None);
        work.wait_for(2).await;
    }

    /// Only the last connection is replaced before there is work again.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_left_long_ago_is_not_replaced() {
        let work = TestWork::new(0..200);
        let target = target(ProviderKind::WebPush, "push.example");
        let mut setup = Setup::new(&work, target, Http::Two);
        let mut first = H2Server::start(setup.accept().await, Some(100)).await;
        let requests = first.requests().await;
        first.answer(requests[0].0, 200, "").await;
        let second = H2Server::start(setup.accept().await, None).await;
        tokio::spawn(second.serve());
        let last = first.requests().await.last().unwrap().0;
        first.go_away(last, NO_ERROR, "").await;
        tokio::spawn(first.serve());
        sleep(MOMENT).await;
        assert_eq!(setup.handle.state().connections, 2);
        sleep(IDLE_TIME / 2).await;
        assert_eq!(setup.handle.state().connections, 1);
        assert_eq!(work.waiting(), 0);

        sleep(IDLE_TIME).await;
        assert!(!setup.has_opened().await, "nothing waits");
    }

    #[tokio::test(start_paused = true)]
    async fn stops_after_the_last_answer() {
        let ways: [fn(&Setup); 2] = [
            |setup| setup.shutdown.stop.cancel(),
            |setup| setup.handle.close(),
        ];
        for stop in ways {
            let work = TestWork::new(0..5);
            let mut setup = Setup::h2(&work);
            let mut server = H2Server::start(setup.accept().await, None).await;
            assert_eq!(server.requests().await.len(), 5);
            stop(&setup);
            sleep(MOMENT).await;
            work.add_urgent([5]);
            assert!(server.requests().await.is_empty());
            for stream in 0..5 {
                assert_eq!(setup.handle.state().connections, 1);
                server.answer(stream * 2 + 1, 200, "").await;
            }
            work.wait_for(5).await;
            assert_eq!(server.request().await, None);
            assert_eq!(setup.handle.state(), ConnectionState::default());
            assert_eq!(work.waiting(), 1);
            sleep(Duration::from_hours(1)).await;
            assert!(!setup.has_opened().await);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn gives_all_jobs_back_at_once_when_the_time_to_stop_is_over() {
        let work = TestWork::new(0..500);
        let mut setup = Setup::h2(&work);
        let mut server = H2Server::start(setup.accept().await, Some(200)).await;
        assert_eq!(server.requests().await.len(), 180);
        server.answer_head(1, 200, false).await;
        setup.shutdown.stop.cancel();
        sleep(MOMENT).await;
        assert!(work.results().is_empty());
        setup.shutdown.abort.cancel();
        let start = Instant::now();
        let results = work.wait_for(180).await;
        assert!(start.elapsed() < MOMENT);
        assert_eq!(results[&0], Ok((200, Bytes::new())));
        let unknown = results
            .values()
            .filter(|result| **result == Err(SendError::NoAnswer));
        assert_eq!(unknown.count(), 179);
        assert_eq!(setup.handle.state(), ConnectionState::default());
    }
}
