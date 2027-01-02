//! Decides when the batches of one webhook are sent. Each webhook has a worker of its own, so one that
//! does not answer holds back nothing of the others.

use std::{collections::VecDeque, future::pending, sync::Arc, time::Duration};

use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

use super::{
    EventBatch, EventsEnd, EventsEnded, handoff::EventMemory, payload::MAX_BYTES, table::Table,
};
use crate::{
    model::{EventBatchId, Lane},
    telemetry::{Buffer, Metrics},
};

/// Requests at a time.
const PLACES: usize = 32;

/// Those of them that only urgent batches get.
const URGENT_PLACES: usize = 8;

/// How soon a batch is found that became due in the table.
const LOOK_INTERVAL: Duration = Duration::from_secs(1);

/// What a worker shares with the others.
#[derive(Clone)]
pub struct Shared {
    pub table: Table,
    pub ended: UnboundedSender<EventsEnded>,
    pub memory: EventMemory,
    /// A worker that holds this many bytes gives further batches back, except for urgent ones.
    pub capacity: usize,
    pub metrics: Metrics,
}

pub struct Worker<S> {
    webhook: Arc<str>,
    /// Makes one try with a batch.
    send: S,
    shared: Shared,
    held_bytes: usize,
    urgent: VecDeque<EventBatch>,
    others: VecDeque<EventBatch>,
    sending: Sending,
    look: Look,
}

/// The requests that have no answer yet.
#[derive(Default)]
struct Sending {
    urgent: usize,
    others: usize,
}

/// The last look at the table.
struct Look {
    is_running: bool,
    /// When the next one is, unless something was left for which there is a place again.
    next_at: Instant,
    left: Left,
}

/// The batches that are still due after a look.
enum Left {
    Nothing,
    /// None of them is urgent.
    Others,
    Unknown,
}

enum Step {
    Sent {
        id: EventBatchId,
        lane: Lane,
        bytes: usize,
        end: EventsEnd,
    },
    Taken {
        limit: usize,
        batches: Vec<EventBatch>,
    },
}

impl<S, F> Worker<S>
where
    S: Fn(EventBatch) -> F,
    F: Future<Output = EventsEnd> + Send + 'static,
{
    pub fn new(webhook: Arc<str>, send: S, shared: Shared) -> Self {
        Self {
            webhook,
            send,
            shared,
            held_bytes: 0,
            urgent: VecDeque::new(),
            others: VecDeque::new(),
            sending: Sending::default(),
            look: Look {
                is_running: false,
                next_at: Instant::now(),
                left: Left::Nothing,
            },
        }
    }

    /// Runs until `stop`. Then it gives back what was not sent, and ends when the open requests have
    /// and `handed_over` has no sender.
    pub async fn run(
        mut self,
        mut handed_over: UnboundedReceiver<EventBatch>,
        stop: CancellationToken,
    ) {
        let mut steps = FuturesUnordered::new();
        loop {
            while let Some(batch) = self.next_batch() {
                steps.push(self.send(batch));
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                Some(step) = steps.next() => self.finish(step),
                Some(batch) = handed_over.recv() => self.accept(batch),
                limit = self.next_look() => steps.push(self.take(limit)),
            }
        }
        while let Some(batch) = handed_over.recv().await {
            self.accept(batch);
        }
        self.give_back_all();
        while let Some(step) = steps.next().await {
            self.finish(step);
            self.give_back_all();
        }
    }

    /// The next one that has a place.
    fn next_batch(&mut self) -> Option<EventBatch> {
        if self.sending.free_places() > 0
            && let Some(batch) = self.urgent.pop_front()
        {
            return Some(batch);
        }
        if self.sending.free_places_for_others() > 0 {
            return self.others.pop_front();
        }
        None
    }

    fn send(&mut self, batch: EventBatch) -> BoxFuture<'static, Step> {
        let (id, lane, bytes) = (batch.id, batch.lane, batch.body.len());
        *self.sending.of(lane) += 1;
        let sent = (self.send)(batch);
        let step = sent.map(move |end| Step::Sent {
            id,
            lane,
            bytes,
            end,
        });
        step.boxed()
    }

    /// Waits until it is time to look at the table, and returns how many batches to take.
    async fn next_look(&self) -> usize {
        if self.look.is_running {
            return pending().await;
        }
        let free_bytes = self.shared.capacity.saturating_sub(self.held_bytes);
        let room = free_bytes.div_ceil(MAX_BYTES);
        let room = room.min(self.sending.free_places_for_others());
        let (limit, is_more_due) = if room > 0 {
            (room, !matches!(self.look.left, Left::Nothing))
        } else if self.sending.free_places() > 0 {
            // Urgent batches come first, so one is enough to know whether there are any.
            (1, matches!(self.look.left, Left::Unknown))
        } else {
            return pending().await;
        };
        if !is_more_due {
            sleep_until(self.look.next_at).await;
        }
        limit
    }

    fn take(&mut self, limit: usize) -> BoxFuture<'static, Step> {
        self.look.is_running = true;
        let (table, webhook) = (self.shared.table.clone(), Arc::clone(&self.webhook));
        async move {
            let batches = table.take(&webhook, limit).await;
            Step::Taken { limit, batches }
        }
        .boxed()
    }

    fn finish(&mut self, step: Step) {
        match step {
            Step::Sent {
                id,
                lane,
                bytes,
                end,
            } => {
                *self.sending.of(lane) -= 1;
                self.let_go(id, bytes, end);
            }
            Step::Taken { limit, batches } => {
                let left = if batches.len() < limit {
                    Left::Nothing
                } else if batches.iter().any(|batch| batch.lane != Lane::Urgent) {
                    Left::Others
                } else {
                    Left::Unknown
                };
                self.look = Look {
                    is_running: false,
                    next_at: Instant::now() + LOOK_INTERVAL,
                    left,
                };
                for batch in batches {
                    self.accept(batch);
                }
            }
        }
    }

    /// Holds a batch until it is sent, or gives it back when there is no room.
    fn accept(&mut self, batch: EventBatch) {
        let bytes = batch.body.len();
        let is_urgent = batch.lane == Lane::Urgent;
        let has_room = is_urgent || self.held_bytes < self.shared.capacity;
        self.held_bytes += bytes;
        self.shared.memory.add(bytes);
        self.measure_memory();
        if !has_room {
            self.let_go(batch.id, bytes, EventsEnd::GivenBack);
        } else if is_urgent {
            self.urgent.push_back(batch);
        } else {
            self.others.push_back(batch);
        }
    }

    fn give_back_all(&mut self) {
        while let Some(batch) = self.urgent.pop_front().or_else(|| self.others.pop_front()) {
            self.let_go(batch.id, batch.body.len(), EventsEnd::GivenBack);
        }
    }

    fn let_go(&mut self, id: EventBatchId, bytes: usize, end: EventsEnd) {
        self.held_bytes -= bytes;
        self.shared.memory.remove(bytes);
        self.measure_memory();
        let ended = self.shared.ended.send(EventsEnded { id, end });
        ended.expect("the ends are stored until all workers have ended");
    }

    fn measure_memory(&self) {
        let used = self.shared.memory.used();
        self.shared.metrics.memory(Buffer::Events, used);
    }
}

impl Sending {
    fn of(&mut self, lane: Lane) -> &mut usize {
        match lane {
            Lane::Urgent => &mut self.urgent,
            Lane::Direct | Lane::Campaign => &mut self.others,
        }
    }

    fn free_places(&self) -> usize {
        PLACES - self.urgent - self.others
    }

    fn free_places_for_others(&self) -> usize {
        let places = PLACES - URGENT_PLACES - self.others;
        places.min(self.free_places())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use tokio::{
        sync::{mpsc::unbounded_channel, oneshot},
        task::JoinHandle,
        time::{sleep, timeout},
    };

    use super::*;
    use crate::{
        outage::OutageLog,
        webhooks::testing::{MemoryQueue, RowState, event_batch},
    };

    /// A worker whose requests get their answers from the test.
    struct Fixture {
        queue: Arc<MemoryQueue>,
        inbox: Option<UnboundedSender<EventBatch>>,
        requests: UnboundedReceiver<Request>,
        memory: EventMemory,
        stop: CancellationToken,
        task: JoinHandle<()>,
    }

    struct Request {
        batch: EventBatch,
        answer: oneshot::Sender<EventsEnd>,
    }

    impl Fixture {
        fn start(due: &[EventBatch], capacity: usize) -> Self {
            let queue = Arc::new(MemoryQueue::default());
            for batch in due {
                queue.add_due(batch);
            }
            let outage_log = OutageLog::new("the database");
            let table = Table::new(Arc::clone(&queue) as _, Arc::new(outage_log));
            let (ended, all_ended) = unbounded_channel();
            let (request, requests) = unbounded_channel();
            let (inbox, handed_over) = unbounded_channel();
            let (memory, stop) = (EventMemory::default(), CancellationToken::new());
            let send = move |batch| {
                let (answer, answered) = oneshot::channel();
                request.send(Request { batch, answer }).unwrap();
                async { answered.await.expect("the test answers") }
            };
            let shared = Shared {
                table: table.clone(),
                ended,
                memory: memory.clone(),
                capacity,
                metrics: Metrics::default(),
            };
            let worker = Worker::new("main".into(), send, shared);
            let work = worker.run(handed_over, stop.clone());
            let recording = table.record(all_ended, CancellationToken::new());
            Self {
                queue,
                inbox: Some(inbox),
                requests,
                memory,
                stop,
                task: tokio::spawn(async { _ = tokio::join!(work, recording) }),
            }
        }

        fn hand_over(&self, batch: &EventBatch) {
            self.queue.add_held(batch);
            self.inbox.as_ref().unwrap().send(batch.clone()).unwrap();
        }

        /// The requests that begin before the next look at the table.
        async fn started(&mut self) -> Vec<Request> {
            sleep(Duration::from_millis(1)).await;
            std::iter::from_fn(|| self.requests.try_recv().ok()).collect()
        }

        async fn stop(mut self) {
            self.stop.cancel();
            self.inbox = None;
            self.task.await.unwrap();
            assert_eq!(self.memory.used(), 0);
        }
    }

    impl Request {
        fn deliver(self) {
            self.answer.send(EventsEnd::Delivered).unwrap();
        }
    }

    fn batches(lane: Lane, count: usize) -> Vec<EventBatch> {
        (0..count).map(|_| event_batch(lane)).collect()
    }

    fn ids<'a>(batches: impl IntoIterator<Item = &'a EventBatch>) -> Vec<EventBatchId> {
        batches.into_iter().map(|batch| batch.id).collect()
    }

    fn ids_of(requests: &[Request]) -> Vec<EventBatchId> {
        ids(requests.iter().map(|request| &request.batch))
    }

    fn delivered() -> RowState {
        RowState::Ended(EventsEnd::Delivered)
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_places_for_urgent_batches() {
        let mut worker = Fixture::start(&[], usize::MAX);
        let direct = batches(Lane::Direct, 30);
        for batch in &direct {
            worker.hand_over(batch);
        }
        let mut sending = worker.started().await;
        assert_eq!(ids_of(&sending), ids(&direct[..24]));

        let urgent = batches(Lane::Urgent, 10);
        for batch in &urgent {
            worker.hand_over(batch);
        }
        let sending_urgent = worker.started().await;
        assert_eq!(ids_of(&sending_urgent), ids(&urgent[..8]));

        // The first free places go to the urgent ones, whoever had them.
        for request in sending.drain(..3) {
            request.deliver();
        }
        let next = worker.started().await;
        assert_eq!(
            ids_of(&next),
            ids(urgent[8..].iter().chain(&direct[24..25]))
        );
        for request in sending.into_iter().chain(sending_urgent).chain(next) {
            request.deliver();
        }
        let last = worker.started().await;
        assert_eq!(ids_of(&last), ids(&direct[25..]));
        last.into_iter().for_each(Request::deliver);
        worker.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn empties_the_table_without_a_pause_and_then_looks_now_and_then() {
        let due = batches(Lane::Direct, 100);
        let mut worker = Fixture::start(&due, usize::MAX);
        let started_at = Instant::now();
        let mut sent = Vec::new();
        while sent.len() < due.len() {
            let requests = worker.started().await;
            assert!(!requests.is_empty(), "it stopped after {}", sent.len());
            assert!(requests.len() <= 24);
            sent.extend(ids_of(&requests));
            requests.into_iter().for_each(Request::deliver);
        }
        assert_eq!(sent, ids(&due));
        assert!(started_at.elapsed() < LOOK_INTERVAL);

        worker.queue.takes.lock().unwrap().clear();
        sleep(LOOK_INTERVAL * 60).await;
        assert_eq!(*worker.queue.takes.lock().unwrap(), [24; 60]);
        let late = event_batch(Lane::Direct);
        worker.queue.add_due(&late);
        sleep(LOOK_INTERVAL).await;
        let requests = worker.started().await;
        assert_eq!(ids_of(&requests), [late.id]);
        requests.into_iter().for_each(Request::deliver);
        let queue = Arc::clone(&worker.queue);
        worker.stop().await;
        assert!(due.iter().all(|batch| queue.state(batch.id) == delivered()));
    }

    #[tokio::test(start_paused = true)]
    async fn finds_an_urgent_batch_in_the_table_while_the_receiver_is_slow() {
        let due = batches(Lane::Direct, 60);
        let mut worker = Fixture::start(&due, usize::MAX);
        let mut slow = worker.started().await;
        assert_eq!(slow.len(), 24);
        sleep(LOOK_INTERVAL * 3).await;
        assert!(worker.started().await.is_empty());

        let urgent = batches(Lane::Urgent, 5);
        for batch in &urgent {
            worker.queue.add_due(batch);
        }
        sleep(LOOK_INTERVAL).await;
        let requests = worker.started().await;
        assert_eq!(ids_of(&requests), ids(&urgent));
        slow.extend(requests);

        while !slow.is_empty() {
            slow.into_iter().for_each(Request::deliver);
            slow = worker.started().await;
        }
        let queue = Arc::clone(&worker.queue);
        worker.stop().await;
        let mut all = due.iter().chain(&urgent);
        assert!(all.all(|batch| queue.state(batch.id) == delivered()));
    }

    #[tokio::test(start_paused = true)]
    async fn what_was_handed_over_goes_before_the_table() {
        let due = batches(Lane::Direct, 1);
        let mut worker = Fixture::start(&[], usize::MAX);
        for batch in &batches(Lane::Direct, 24 + 10) {
            worker.hand_over(batch);
        }
        let mut sending = worker.started().await;
        worker.queue.add_due(&due[0]);
        for request in sending.drain(..10) {
            request.deliver();
        }
        sending.extend(worker.started().await);
        assert!(!ids_of(&sending).contains(&due[0].id));
        assert_eq!(worker.queue.state(due[0].id), RowState::Due);

        sending.into_iter().for_each(Request::deliver);
        sleep(LOOK_INTERVAL).await;
        let requests = worker.started().await;
        assert_eq!(ids_of(&requests), [due[0].id]);
        requests.into_iter().for_each(Request::deliver);
        worker.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn gives_back_what_it_cannot_hold_unless_it_is_urgent() {
        let large = |lane| EventBatch {
            body: vec![b' '; MAX_BYTES].into(),
            ..event_batch(lane)
        };
        let due = vec![large(Lane::Direct); 1];
        let mut worker = Fixture::start(&due, 2 * MAX_BYTES);
        let direct = [Lane::Direct; 3].map(large);
        for batch in &direct {
            worker.hand_over(batch);
        }
        let urgent = large(Lane::Urgent);
        worker.hand_over(&urgent);
        let requests = worker.started().await;
        assert_eq!(ids_of(&requests), ids([&direct[0], &direct[1], &urgent]));
        assert_eq!(worker.memory.used(), 3 * MAX_BYTES);
        let row = worker.queue.row(direct[2].id);
        assert_eq!((row.0.tries, row.1), (0, RowState::Due));
        assert_eq!(worker.queue.state(due[0].id), RowState::Due);

        for request in requests {
            request.deliver();
        }
        let mut rest = worker.started().await;
        while rest.len() < 2 {
            sleep(LOOK_INTERVAL).await;
            rest.extend(worker.started().await);
        }
        assert_eq!(*worker.queue.takes.lock().unwrap().last().unwrap(), 2);
        rest.into_iter().for_each(Request::deliver);
        worker.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn gives_back_at_the_stop_what_it_has_not_sent() {
        let mut worker = Fixture::start(&[], usize::MAX);
        let direct = batches(Lane::Direct, 30);
        for batch in &direct {
            worker.hand_over(batch);
        }
        let mut sending = worker.started().await;
        let queue = Arc::clone(&worker.queue);
        let last = event_batch(Lane::Urgent);
        worker.stop.cancel();
        worker.hand_over(&last);
        let mut stopping = Box::pin(worker.stop());
        let early = timeout(Duration::from_secs(60), &mut stopping).await;
        assert!(early.is_err(), "it did not wait for the answers");
        for batch in direct[24..].iter().chain([&last]) {
            let row = queue.row(batch.id);
            assert_eq!((row.0.tries, row.1), (0, RowState::Due));
        }

        let end = EventsEnd::Later {
            due_at: 1,
            error: "status 500".into(),
        };
        let failed = sending.pop().unwrap();
        let failed_id = failed.batch.id;
        failed.answer.send(end.clone()).unwrap();
        sending.into_iter().for_each(Request::deliver);
        stopping.await;
        assert_eq!(queue.state(failed_id), RowState::Ended(end));
        assert_eq!(queue.due(), 7);
        let is_held = |batch: &EventBatch| queue.state(batch.id) == RowState::Held;
        assert!(!direct.iter().any(is_held));
    }

    #[tokio::test(start_paused = true)]
    async fn looks_again_after_an_outage_of_the_database() {
        let due = batches(Lane::Direct, 1);
        let mut worker = Fixture::start(&[], usize::MAX);
        worker.queue.is_failing.store(true, Relaxed);
        worker.queue.add_due(&due[0]);
        sleep(LOOK_INTERVAL * 10).await;
        assert!(worker.started().await.is_empty());
        assert!(worker.queue.takes.lock().unwrap().len() <= 11);
        worker.queue.is_failing.store(false, Relaxed);
        sleep(LOOK_INTERVAL).await;
        let requests = worker.started().await;
        assert_eq!(ids_of(&requests), [due[0].id]);
        requests.into_iter().for_each(Request::deliver);
        worker.stop().await;
    }
}
