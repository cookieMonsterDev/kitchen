//! Group commit: writes that arrive while a transaction is being committed share the
//! next one, so throughput does not depend on the latency of a commit.

use std::{sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use sqlx::{Any, AnyConnection, AnyPool, Connection, pool::PoolConnection};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep, timeout},
};

use super::{StoreError, engine::Engine, run_on};

/// Writes waiting beyond this number are refused, which reaches clients as `503`.
const QUEUE_CAPACITY: usize = 4096;
const MAX_BATCH: usize = 256;

/// A transaction takes no more writes after this time. Far from the database, a full batch would
/// otherwise take too long, for itself and for the other nodes that wait.
const BATCH_TIME: Duration = Duration::from_millis(250);

/// Pause between two transactions, and between two tries to start one while another node
/// writes, where nodes cannot queue for their turn. With the same pause for all, each finds one
/// soon.
const TURN_GAP: Duration = Duration::from_millis(1);

/// How long a write waits for those of other nodes, like `lock_timeout` in
/// [`Engine::writer`].
const TURN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the writer keeps its connection for the next transaction. The pool tests each one that
/// comes back, and under load the next transaction would wait for that. It also has to get it back
/// before it can close.
const CONNECTION_KEPT: Duration = Duration::from_millis(100);

/// The number of committed writes, or the position of the one that the database refused.
type Outcome = Result<usize, (usize, sqlx::Error)>;

#[derive(Clone)]
pub struct Writer {
    queue: mpsc::Sender<Box<dyn Write>>,
    pool: AnyPool,
}

impl Writer {
    /// Starts the task that runs one transaction after another on `pool`.
    pub fn start(engine: Engine, pool: AnyPool) -> Self {
        let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(run_batches(engine, pool.clone(), receiver));
        Self { queue, pool }
    }

    /// Runs `write` on `input` in a transaction shared with other writes and returns its
    /// result after the commit. `write` runs again when another write fails the
    /// transaction, so it must have no effect outside the database.
    pub async fn run<I, T, F>(&self, input: I, write: F) -> Result<T, StoreError>
    where
        I: Send + 'static,
        T: Send + 'static,
        F: for<'a> Fn(&'a I, &'a mut AnyConnection) -> BoxFuture<'a, sqlx::Result<T>>
            + Send
            + 'static,
    {
        let (reply, result) = oneshot::channel();
        let pending = Pending {
            input,
            write,
            output: None,
            reply,
        };
        self.queue
            .try_send(Box::new(pending))
            .map_err(|_| StoreError::Busy)?;
        // The task that runs the writes ended, maybe during the commit.
        let lost = |_| StoreError::Unconfirmed(Arc::new(sqlx::Error::WorkerCrashed));
        result.await.map_err(lost)?
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

trait Write: Send {
    fn apply<'a>(
        &'a mut self,
        connection: &'a mut AnyConnection,
    ) -> BoxFuture<'a, sqlx::Result<()>>;
    fn finish(self: Box<Self>, result: Result<(), StoreError>);
}

struct Pending<I, T, F> {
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
    fn apply<'a>(
        &'a mut self,
        connection: &'a mut AnyConnection,
    ) -> BoxFuture<'a, sqlx::Result<()>> {
        let result = (self.write)(&self.input, connection);
        let output = &mut self.output;
        Box::pin(async move {
            *output = Some(result.await?);
            Ok(())
        })
    }

    fn finish(self: Box<Self>, result: Result<(), StoreError>) {
        let Self { output, reply, .. } = *self;
        let result = result.map(|()| output.expect("a committed write has its output"));
        // The caller may have gone away; the write stands either way.
        let _ = reply.send(result);
    }
}

async fn run_batches(engine: Engine, pool: AnyPool, mut queue: mpsc::Receiver<Box<dyn Write>>) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    let mut kept = None;
    loop {
        let writes = queue.recv_many(&mut batch, MAX_BATCH);
        let received = match kept {
            Some(_) => timeout(CONNECTION_KEPT, writes).await,
            None => Ok(writes.await),
        };
        match received {
            Ok(0) => return,
            Ok(_) => {}
            Err(_) => kept = None,
        }
        while !batch.is_empty() {
            let mut is_committing = false;
            match run_batch(engine, &pool, &mut kept, &mut batch, &mut is_committing).await {
                Ok(Ok(count)) => {
                    for write in batch.drain(..count) {
                        write.finish(Ok(()));
                    }
                }
                // The others are tried again without it.
                Ok(Err((refused, error))) => batch.remove(refused).finish(Err(error.into())),
                Err(error) => {
                    let error = Arc::new(error);
                    let failure = if is_committing {
                        StoreError::Unconfirmed
                    } else {
                        StoreError::Database
                    };
                    for write in batch.drain(..) {
                        write.finish(Err(failure(Arc::clone(&error))));
                    }
                }
            }
            if !engine.queues_writers() {
                sleep(TURN_GAP).await;
            }
        }
    }
}

/// Runs [`commit`] on the connection that was kept, if any, and keeps it if nothing went wrong.
async fn run_batch(
    engine: Engine,
    pool: &AnyPool,
    kept: &mut Option<PoolConnection<Any>>,
    batch: &mut [Box<dyn Write>],
    is_committing: &mut bool,
) -> sqlx::Result<Outcome> {
    let mut connection = match kept.take().filter(|_| !pool.is_closed()) {
        Some(connection) => connection,
        None => pool.acquire().await?,
    };
    let outcome = run_on(&mut connection, async |connection| {
        commit(engine, connection, batch, is_committing).await
    });
    let outcome = outcome.await?;
    if outcome.is_ok() && !pool.is_closed() {
        *kept = Some(connection);
    }
    Ok(outcome)
}

/// Commits the first writes together, once no other node writes, and returns their number. When the
/// database refuses one of them, commits none and returns its position with the error.
///
/// Sets `is_committing` before the commit. From then on, also when this future is dropped, only a
/// success tells whether the writes are stored.
async fn commit(
    engine: Engine,
    connection: &mut AnyConnection,
    batch: &mut [Box<dyn Write>],
    is_committing: &mut bool,
) -> sqlx::Result<Outcome> {
    let deadline = Instant::now() + TURN_TIMEOUT;
    let mut transaction = loop {
        // PostgreSQL waits here.
        match connection.begin_with(engine.begin_write()).await {
            Err(error) if engine.is_locked(&error) && Instant::now() < deadline => {
                sleep(TURN_GAP).await;
            }
            result => break result?,
        }
    };
    let start = Instant::now();
    let mut count = 0;
    for write in batch {
        if let Err(error) = write.apply(&mut transaction).await {
            return Ok(Err((count, error)));
        }
        count += 1;
        if start.elapsed() > BATCH_TIME {
            break;
        }
    }
    *is_committing = true;
    transaction.commit().await?;
    Ok(Ok(count))
}

#[cfg(test)]
mod testing {
    use sqlx::Executor;

    use super::*;

    impl Writer {
        /// From now on every write is stored, but its commit fails, like that of a connection that
        /// breaks before the answer comes. Only for one write at a time.
        pub fn lose_answers(&mut self) {
            let (queue, mut writes) = mpsc::channel(QUEUE_CAPACITY);
            let writer = std::mem::replace(&mut self.queue, queue);
            tokio::spawn(async move {
                while let Some(write) = writes.recv().await {
                    let _ = writer.send(Box::new(StoredUnanswered(write))).await;
                }
            });
        }
    }

    struct StoredUnanswered(Box<dyn Write>);

    impl Write for StoredUnanswered {
        fn apply<'a>(
            &'a mut self,
            connection: &'a mut AnyConnection,
        ) -> BoxFuture<'a, sqlx::Result<()>> {
            Box::pin(async move {
                self.0.apply(connection).await?;
                connection.execute("COMMIT").await?;
                // The commit of the writer comes after this one. SQLite refuses it, but PostgreSQL
                // would only warn.
                if connection.backend_name() == "PostgreSQL" {
                    let end = "SELECT pg_terminate_backend(pg_backend_pid())";
                    connection.execute(end).await.unwrap_err();
                }
                Ok(())
            })
        }

        fn finish(self: Box<Self>, result: Result<(), StoreError>) {
            self.0.finish(result);
        }
    }
}
