//! Runs the transactions that write, in the order of their importance. Writes of one kind that wait
//! share a transaction, so the throughput does not depend on the time of a commit.

use std::{
    collections::VecDeque,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use futures_util::{FutureExt, future::BoxFuture};
use opentelemetry::{
    KeyValue,
    trace::{SpanKind, TraceContextExt},
};
use sqlx::{Any, AnyConnection, AnyPool, Connection, any::AnyConnectOptions, pool::PoolConnection};
use tokio::{
    sync::{Notify, oneshot},
    time::{Instant, sleep, timeout},
};
use tokio_util::task::TaskTracker;

use super::{StoreError, engine::Engine, row, run_on};
use crate::{
    locks::lock,
    model::Lane,
    telemetry::{CommitKind, Metrics},
};

/// Writes of one queue beyond this number are refused, which reaches callers as `503`.
const QUEUE_CAPACITY: usize = 4096;

const MAX_BATCH: usize = 256;

/// A transaction takes no more writes after this time, because urgent messages wait for it.
const BATCH_TIME: Duration = Duration::from_millis(10);

/// How long other work can wait while urgent work never ends. Then one of its transactions goes first.
const PATIENCE: Duration = Duration::from_millis(50);

/// Pause after a transaction in the SQLite file, and between two tries to start one while another process
/// writes to it, such as the previous one of this node. With the same pause for both, each finds one soon.
const TURN_GAP: Duration = Duration::from_millis(1);

/// How long a write waits for those of other nodes, like `lock_timeout` in PostgreSQL.
const TURN_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a transaction runs again that PostgreSQL ended for the sake of another one.
const MAX_CONFLICTS: u32 = 3;

/// How long a connection is kept for the next transaction. The pool tests each one that comes back,
/// and has to get all of them back before it can close.
const CONNECTION_KEPT: Duration = Duration::from_millis(100);

/// The kinds of writes that wait. The first two go before all others, which take turns: results have to
/// get their turn while requests never end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queue {
    /// Without its lease, a node would have to drop everything.
    Lease,
    /// Accepts and takes of urgent messages.
    Urgent,
    Accept,
    Record,
    /// Registrations, takes, changes by the API and pruning.
    Other,
}

const QUEUES: usize = 5;

impl Queue {
    const TURNS: [Self; 3] = [Self::Accept, Self::Record, Self::Other];

    /// The one for what a node takes from a table.
    pub fn of_take(lane: Lane) -> Self {
        if lane == Lane::Urgent {
            Self::Urgent
        } else {
            Self::Other
        }
    }

    /// The [`Line`] that serves it.
    fn line(self, engine: Engine) -> usize {
        match (engine, self) {
            (Engine::Sqlite, _) | (_, Self::Lease | Self::Urgent) => 0,
            (_, Self::Accept) => 1,
            (_, Self::Record) => 2,
            (_, Self::Other) => 3,
        }
    }
}

/// A part of a transaction.
pub trait Write: Send {
    fn kind(&self) -> CommitKind;

    /// Runs again when another write fails the transaction, so it must have no effect outside the
    /// database.
    fn apply<'a>(
        &'a mut self,
        connection: &'a mut AnyConnection,
    ) -> BoxFuture<'a, sqlx::Result<()>>;

    /// The rows of the last run, for metrics.
    fn rows(&self) -> usize;

    /// Tells the result. It is `Ok` only after the commit.
    fn finish(self: Box<Self>, result: Result<(), StoreError>);
}

#[derive(Clone)]
pub struct Writer(Arc<Shared>);

struct Shared {
    engine: Engine,
    pool: AnyPool,
    lines: Vec<Arc<Line>>,
    tasks: TaskTracker,
    #[cfg(test)]
    answers: testing::Answers,
}

/// The tasks end with the last handle, after the writes that wait.
impl Drop for Shared {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Shared {
    fn stop(&self) {
        self.tasks.close();
        for line in &self.lines {
            line.lock().is_closed = true;
            line.changed.notify_one();
        }
    }
}

impl Writer {
    /// Starts the tasks that run one transaction after another: one for SQLite, which has one writer
    /// at a time, and several for PostgreSQL.
    pub async fn start(
        engine: Engine,
        options: AnyConnectOptions,
        metrics: &Metrics,
    ) -> sqlx::Result<Self> {
        let count = match engine {
            Engine::Sqlite => 1,
            Engine::Postgres => 4,
        };
        let shared = Shared {
            engine,
            pool: engine.writers(count, options).await?,
            lines: (0..count).map(|_| Arc::default()).collect(),
            tasks: TaskTracker::new(),
            #[cfg(test)]
            answers: testing::Answers::default(),
        };
        for line in &shared.lines {
            let task = Task {
                engine,
                pool: shared.pool.clone(),
                line: Arc::clone(line),
                metrics: metrics.clone(),
                #[cfg(test)]
                answers: Arc::clone(&shared.answers),
            };
            shared.tasks.spawn(task.run());
        }
        Ok(Self(Arc::new(shared)))
    }

    /// Runs `write` on `input` in a transaction, which it may share with others of the same queue, and
    /// returns its result after the commit. `write` can run more than once, so it must have no effect
    /// outside the database.
    pub async fn run<I, T, F>(&self, queue: Queue, input: I, write: F) -> Result<T, StoreError>
    where
        I: Send + 'static,
        T: Send + 'static,
        F: for<'a> Fn(&'a I, &'a mut AnyConnection) -> BoxFuture<'a, sqlx::Result<T>>
            + Send
            + 'static,
    {
        self.run_as(queue, CommitKind::Other, |_| 1, |_| {}, input, write)
            .await
    }

    /// The same with what metrics need. When the caller is gone, or when nobody knows whether the write
    /// is stored, its output is dropped.
    pub async fn run_as<I, T, F>(
        &self,
        queue: Queue,
        kind: CommitKind,
        rows: fn(&T) -> usize,
        committed: fn(&mut T),
        input: I,
        write: F,
    ) -> Result<T, StoreError>
    where
        I: Send + 'static,
        T: Send + 'static,
        F: for<'a> Fn(&'a I, &'a mut AnyConnection) -> BoxFuture<'a, sqlx::Result<T>>
            + Send
            + 'static,
    {
        let (reply, result) = oneshot::channel();
        let pending = Pending {
            kind,
            rows,
            committed,
            input,
            write,
            output: None,
            reply,
        };
        self.push(queue, Box::new(pending));
        result.await.map_err(|_| crashed())?
    }

    /// Lets `write` wait for its turn. If it cannot, it is finished at once.
    pub fn push(&self, queue: Queue, write: Box<dyn Write>) {
        let line = &self.0.lines[queue.line(self.0.engine)];
        let mut state = line.lock();
        let writes = &mut state.queues[queue as usize];
        let refusal = if writes.len() >= QUEUE_CAPACITY {
            StoreError::Busy
        } else if state.is_closed {
            sqlx::Error::PoolClosed.into()
        } else {
            state.queues[queue as usize].push_back((Instant::now(), write));
            line.changed.notify_one();
            return;
        };
        drop(state);
        write.finish(Err(refusal));
    }

    /// Ends after the writes that wait.
    pub async fn close(&self) {
        self.0.stop();
        self.0.tasks.wait().await;
        self.0.pool.close().await;
    }
}

struct Pending<I, T, F> {
    kind: CommitKind,
    rows: fn(&T) -> usize,
    committed: fn(&mut T),
    input: I,
    write: F,
    output: Option<T>,
    reply: oneshot::Sender<Result<T, StoreError>>,
}

impl<I, T, F> Write for Pending<I, T, F>
where
    I: Send,
    T: Send,
    F: for<'a> Fn(&'a I, &'a mut AnyConnection) -> BoxFuture<'a, sqlx::Result<T>> + Send,
{
    fn kind(&self) -> CommitKind {
        self.kind
    }

    fn apply<'a>(
        &'a mut self,
        connection: &'a mut AnyConnection,
    ) -> BoxFuture<'a, sqlx::Result<()>> {
        self.output = None;
        let result = (self.write)(&self.input, connection);
        let output = &mut self.output;
        Box::pin(async move {
            *output = Some(result.await?);
            Ok(())
        })
    }

    fn rows(&self) -> usize {
        self.output.as_ref().map_or(0, self.rows)
    }

    fn finish(self: Box<Self>, result: Result<(), StoreError>) {
        let Self {
            output,
            reply,
            committed,
            ..
        } = *self;
        let result = result.map(|()| {
            let mut output = output.expect("a committed write has its output");
            committed(&mut output);
            output
        });
        // The caller may have gone away.
        let _ = reply.send(result);
    }
}

/// The writes that wait for one task.
#[derive(Default)]
struct Line {
    state: Mutex<Waiting>,
    changed: Notify,
}

#[derive(Default)]
struct Waiting {
    /// With the time since when each waits.
    queues: [VecDeque<(Instant, Box<dyn Write>)>; QUEUES],
    /// The number of the last turn of each.
    turns: [u64; QUEUES],
    last: Option<Queue>,
    is_closed: bool,
}

impl Line {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        lock(&self.state)
    }

    /// The writes of the next transaction, or `None` after the last one.
    async fn next(&self) -> Option<(Queue, Vec<Box<dyn Write>>)> {
        loop {
            {
                let mut waiting = self.lock();
                if let Some(queue) = waiting.next() {
                    let writes = &mut waiting.queues[queue as usize];
                    let count = writes.len().min(MAX_BATCH);
                    let writes = writes.drain(..count).map(|(_, write)| write);
                    return Some((queue, writes.collect()));
                }
                if waiting.is_closed {
                    return None;
                }
            }
            self.changed.notified().await;
        }
    }

    /// Puts writes back that did not fit in the transaction.
    fn put_back(&self, queue: Queue, writes: Vec<Box<dyn Write>>) {
        let now = Instant::now();
        let mut waiting = self.lock();
        for write in writes.into_iter().rev() {
            waiting.queues[queue as usize].push_front((now, write));
        }
    }
}

impl Waiting {
    /// Chooses whose turn it is.
    fn next(&mut self) -> Option<Queue> {
        let since = |queue: Queue| self.queues[queue as usize].front().map(|(since, _)| *since);
        let mut others = Queue::TURNS.into_iter();
        let is_overdue =
            |queue| since(queue).is_some_and(|since: Instant| since.elapsed() > PATIENCE);
        let has_urgent = since(Queue::Urgent).is_some()
            && !(self.last == Some(Queue::Urgent) && others.any(is_overdue));
        let queue = if since(Queue::Lease).is_some() {
            Queue::Lease
        } else if has_urgent {
            Queue::Urgent
        } else {
            let waiting = Queue::TURNS
                .into_iter()
                .filter(|queue| since(*queue).is_some());
            waiting.min_by_key(|queue| self.turns[*queue as usize])?
        };
        self.turns[queue as usize] = self.turns.iter().max().map_or(1, |last| last + 1);
        self.last = Some(queue);
        Some(queue)
    }
}

/// Runs the transactions of a [`Line`].
struct Task {
    engine: Engine,
    pool: AnyPool,
    line: Arc<Line>,
    metrics: Metrics,
    #[cfg(test)]
    answers: testing::Answers,
}

/// What became of a transaction.
enum Outcome {
    /// It has the first writes, as many as there was time for.
    Committed(usize),
    /// The database refused the write at this position, and nothing is stored.
    Refused(usize, sqlx::Error),
    /// The write at this position panicked, and nothing is stored.
    Panicked(usize),
    Failed(StoreError),
}

impl Task {
    async fn run(self) {
        let mut kept = None;
        loop {
            let next = self.line.next();
            let next = match kept {
                Some(_) => timeout(CONNECTION_KEPT, next).await,
                None => Ok(next.await),
            };
            match next {
                Ok(Some((queue, batch))) => self.write(&mut kept, queue, batch).await,
                Ok(None) => return,
                Err(_) => kept = None,
            }
        }
    }

    async fn write(
        &self,
        kept: &mut Option<PoolConnection<Any>>,
        queue: Queue,
        mut batch: Vec<Box<dyn Write>>,
    ) {
        let mut conflicts = 0;
        while !batch.is_empty() {
            // No panic may end the task, because all writes wait for it.
            let outcome = AssertUnwindSafe(self.try_write(kept, &mut batch)).catch_unwind();
            let outcome = outcome.await.unwrap_or_else(|_| Outcome::Failed(crashed()));
            if self.engine == Engine::Sqlite {
                sleep(TURN_GAP).await;
            }
            match outcome {
                Outcome::Committed(count) => {
                    let rest = batch.split_off(count);
                    for write in batch {
                        write.finish(Ok(()));
                    }
                    // Another queue may be next.
                    return self.line.put_back(queue, rest);
                }
                Outcome::Refused(_, error)
                    if self.engine.is_conflict(&error) && conflicts < MAX_CONFLICTS =>
                {
                    conflicts += 1;
                }
                // The others are tried again without it.
                Outcome::Refused(position, error) => {
                    let error = self.engine.failure(error);
                    batch.remove(position).finish(Err(error));
                }
                Outcome::Panicked(position) => {
                    batch.remove(position).finish(Err(StoreError::Panicked));
                }
                Outcome::Failed(error) => {
                    for write in batch {
                        write.finish(Err(error.clone()));
                    }
                    return;
                }
            }
        }
    }

    /// Commits the first writes together, and keeps the connection if it works.
    async fn try_write(
        &self,
        kept: &mut Option<PoolConnection<Any>>,
        batch: &mut [Box<dyn Write>],
    ) -> Outcome {
        let connection = match kept.take() {
            Some(connection) => Ok(connection),
            None => self.pool.acquire().await,
        };
        let mut connection = match connection {
            Ok(connection) => connection,
            Err(error) => return Outcome::Failed(error.into()),
        };
        let mut is_committing = false;
        let result = run_on(&mut connection, async |connection| {
            self.commit(connection, batch, &mut is_committing).await
        });
        match result.await {
            Ok(outcome) => {
                if matches!(outcome, Outcome::Panicked(_)) {
                    // It may be in the middle of a statement.
                    connection.close_on_drop();
                } else {
                    *kept = Some(connection);
                }
                outcome
            }
            Err(error) if is_committing => {
                connection.close_on_drop();
                Outcome::Failed(StoreError::Unconfirmed(Arc::new(error)))
            }
            Err(error) => {
                connection.close_on_drop();
                Outcome::Failed(error.into())
            }
        }
    }

    /// Sets `is_committing` before the commit. From then on, also when this future is dropped, only a
    /// success tells whether the writes are stored.
    async fn commit(
        &self,
        connection: &mut AnyConnection,
        batch: &mut [Box<dyn Write>],
        is_committing: &mut bool,
    ) -> sqlx::Result<Outcome> {
        let kind = batch[0].kind();
        let span = matches!(kind, CommitKind::Accept | CommitKind::Record)
            .then(|| self.metrics.span(kind.name(), SpanKind::Client));
        let deadline = Instant::now() + TURN_TIMEOUT;
        let mut transaction = loop {
            match connection.begin_with(self.engine.begin_write()).await {
                Err(error) if self.engine.is_locked(&error) && Instant::now() < deadline => {
                    sleep(TURN_GAP).await;
                }
                result => break result?,
            }
        };
        let start = Instant::now();
        let mut count = 0;
        for write in batch.iter_mut() {
            let applied = AssertUnwindSafe(async { write.apply(&mut transaction).await });
            match applied.catch_unwind().await {
                Ok(Ok(())) => {}
                Ok(Err(error)) if is_refusal(self.engine, &error) => {
                    transaction.rollback().await?;
                    return Ok(Outcome::Refused(count, error));
                }
                // The connection is of no use, or no write can succeed.
                Ok(Err(error)) => return Err(error),
                Err(_) => return Ok(Outcome::Panicked(count)),
            }
            count += 1;
            if start.elapsed() > BATCH_TIME {
                break;
            }
        }
        #[cfg(test)]
        let lost = testing::next(&self.answers);
        *is_committing = true;
        #[cfg(test)]
        if let Some(lost) = lost {
            return Err(lost.end(transaction).await);
        }
        transaction.commit().await?;
        let rows = batch[..count].iter().map(|write| write.rows()).sum();
        if let Some(context) = span {
            let rows = KeyValue::new("rows", i64::try_from(rows).unwrap_or(i64::MAX));
            context.span().set_attribute(rows);
        }
        self.metrics.committed(kind, start.elapsed(), rows);
        Ok(Outcome::Committed(count))
    }
}

/// Nobody tells what became of a write, which may have been in the middle of its commit.
pub fn crashed() -> StoreError {
    StoreError::Unconfirmed(Arc::new(sqlx::Error::WorkerCrashed))
}

/// Whether an error is about the write, and not about the connection or the whole database.
fn is_refusal(engine: Engine, error: &sqlx::Error) -> bool {
    let is_answer = error.as_database_error().is_some() && !engine.is_broken(error);
    is_answer || row::is_about_content(error)
}

#[cfg(test)]
pub mod testing {
    use sqlx::Transaction;

    use super::*;

    /// A commit whose answer never comes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum LostAnswer {
        Stored,
        NotStored,
    }

    impl LostAnswer {
        pub const ALL: [Self; 2] = [Self::Stored, Self::NotStored];

        pub(super) async fn end(self, transaction: Transaction<'_, Any>) -> sqlx::Error {
            let end = match self {
                Self::Stored => transaction.commit().await,
                Self::NotStored => transaction.rollback().await,
            };
            end.unwrap();
            super::super::engine::timed_out()
        }
    }

    pub(super) type Answers = Arc<Mutex<VecDeque<Option<LostAnswer>>>>;

    pub(super) fn next(answers: &Answers) -> Option<LostAnswer> {
        answers.lock().unwrap().pop_front().flatten()
    }

    impl Writer {
        /// Loses the answer of the next commit, or of the one after so many others.
        pub fn lose_answer(&self, after: usize, answer: LostAnswer) {
            let mut answers = self.0.answers.lock().unwrap();
            answers.clear();
            answers.extend(std::iter::repeat_n(None, after));
            answers.push_back(Some(answer));
        }

        /// A connection like those that write.
        pub async fn connect(&self) -> PoolConnection<Any> {
            self.0.pool.acquire().await.unwrap()
        }

        /// How many writes wait.
        pub fn waiting(&self, queue: Queue) -> usize {
            let line = &self.0.lines[queue.line(self.0.engine)];
            line.lock().queues[queue as usize].len()
        }
    }
}
