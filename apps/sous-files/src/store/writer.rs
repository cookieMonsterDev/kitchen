//! Group commit: writes that arrive while a transaction is being committed share the
//! next one, so throughput does not depend on the latency of a commit.

use std::{sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep},
};

use super::{StoreError, is_locked};

/// Writes waiting beyond this number are refused, which reaches clients as `503`.
const QUEUE_CAPACITY: usize = 4096;
const MAX_BATCH: usize = 256;

/// Pause between two transactions, and between two tries to start one while another node
/// writes. Nodes that share the file cannot queue for their turn. With the same pause for all,
/// each finds one soon.
const TURN_GAP: Duration = Duration::from_millis(1);

/// How long a write waits for those of other nodes.
const TURN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Writer {
    queue: mpsc::Sender<Box<dyn Write>>,
    pool: SqlitePool,
}

impl Writer {
    /// Starts the task that runs one transaction after another on `pool`.
    pub fn start(pool: SqlitePool) -> Self {
        let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(run_batches(pool.clone(), receiver));
        Self { queue, pool }
    }

    /// Runs `write` on `input` in a transaction shared with other writes and returns its
    /// result after the commit. `write` runs again when another write fails the
    /// transaction, so it must have no effect outside the database.
    pub async fn run<I, T, F>(&self, input: I, write: F) -> Result<T, StoreError>
    where
        I: Send + 'static,
        T: Send + 'static,
        F: for<'a> Fn(&'a I, &'a mut SqliteConnection) -> BoxFuture<'a, sqlx::Result<T>>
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
        result.await.map_err(|_| StoreError::Busy)?
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

trait Write: Send {
    fn apply<'a>(
        &'a mut self,
        connection: &'a mut SqliteConnection,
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
    F: for<'a> Fn(&'a I, &'a mut SqliteConnection) -> BoxFuture<'a, sqlx::Result<T>> + Send,
{
    fn apply<'a>(
        &'a mut self,
        connection: &'a mut SqliteConnection,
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

async fn run_batches(pool: SqlitePool, mut queue: mpsc::Receiver<Box<dyn Write>>) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    while queue.recv_many(&mut batch, MAX_BATCH).await > 0 {
        while !batch.is_empty() {
            match commit(&pool, &mut batch).await {
                Ok(()) => {
                    for write in batch.drain(..) {
                        write.finish(Ok(()));
                    }
                }
                // The others are tried again without it.
                Err((Some(refused), error)) => batch.remove(refused).finish(Err(error.into())),
                Err((None, error)) => {
                    let error = Arc::new(error);
                    for write in batch.drain(..) {
                        write.finish(Err(StoreError::Database(Arc::clone(&error))));
                    }
                }
            }
            sleep(TURN_GAP).await;
        }
    }
}

/// Waits until no other node writes. A transaction that started as a read could not wait later.
async fn begin(pool: &SqlitePool) -> sqlx::Result<Transaction<'static, Sqlite>> {
    let deadline = Instant::now() + TURN_TIMEOUT;
    loop {
        match pool.begin_with("BEGIN IMMEDIATE").await {
            Err(error) if is_locked(&error) && Instant::now() < deadline => {
                sleep(TURN_GAP).await;
            }
            result => return result,
        }
    }
}

/// Commits all writes or none. An error comes with the position of the write that caused it,
/// unless it concerns the whole transaction.
async fn commit(
    pool: &SqlitePool,
    batch: &mut [Box<dyn Write>],
) -> Result<(), (Option<usize>, sqlx::Error)> {
    let mut transaction = begin(pool).await.map_err(|error| (None, error))?;
    for (position, write) in batch.iter_mut().enumerate() {
        let result = write.apply(&mut transaction).await;
        result.map_err(|error| (Some(position), error))?;
    }
    transaction.commit().await.map_err(|error| (None, error))
}
