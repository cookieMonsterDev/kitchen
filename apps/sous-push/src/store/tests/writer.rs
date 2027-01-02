//! The order of the transactions, and what a failure of one write means for the others.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::future::BoxFuture;
use sqlx::{AnyConnection, Executor};
use tokio::time::timeout;

use super::{Hold, accept, number, settle};
use crate::{
    model::NodeId,
    store::{
        Engine, Queue, Store, StoreError,
        testing::TestDatabase,
        writer::{Write, Writer},
    },
    telemetry::CommitKind,
    testing::{message, user},
};

/// Adds a node, so that the order of the commits can be seen.
async fn add(store: &Store, queue: Queue, node: NodeId) -> Result<(), StoreError> {
    let insert = store.writer.run(queue, node, |node, connection| {
        let query = sqlx::query("INSERT INTO nodes VALUES ($1, 1)").bind(*node);
        Box::pin(async move { query.execute(connection).await.map(|_| ()) })
    });
    insert.await
}

#[tokio::test]
async fn urgent_work_waits_for_at_most_one_transaction() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let order = Arc::new(Mutex::new(Vec::new()));
    // Everything that waits for one task of the writer: all of SQLite, and one queue of PostgreSQL.
    let hold = Hold::start(&store, Queue::Other).await;
    let mut writes = Vec::new();
    for (position, queue) in [
        Queue::Other,
        Queue::Record,
        Queue::Accept,
        Queue::Urgent,
        Queue::Lease,
    ]
    .into_iter()
    .enumerate()
    {
        let (store, order) = (store.clone(), Arc::clone(&order));
        writes.push(tokio::spawn(async move {
            add(&store, queue, position as NodeId).await.unwrap();
            order.lock().unwrap().push(queue);
        }));
        settle().await;
    }
    if store.engine == Engine::Postgres {
        // They have connections of their own, so they do not wait at all.
        for write in writes.drain(1..) {
            write.await.unwrap();
        }
        let order = order.lock().unwrap();
        assert!(order.contains(&Queue::Urgent) && !order.contains(&Queue::Other));
    }
    hold.end().await;
    for write in writes {
        write.await.unwrap();
    }
    if store.engine == Engine::Sqlite {
        let order = order.lock().unwrap();
        // The others take turns: this one had its turn most recently.
        let expected = [
            Queue::Lease,
            Queue::Urgent,
            Queue::Accept,
            Queue::Record,
            Queue::Other,
        ];
        assert_eq!(*order, expected);
    }
}

/// An urgent write that brings the next one with it, until it is told to stop.
struct Endless {
    writer: Writer,
    is_stopped: Arc<AtomicBool>,
}

impl Write for Endless {
    fn kind(&self) -> CommitKind {
        CommitKind::Other
    }

    fn apply<'a>(&'a mut self, _: &'a mut AnyConnection) -> BoxFuture<'a, sqlx::Result<()>> {
        if !self.is_stopped.load(Ordering::Relaxed) {
            let next = Self {
                writer: self.writer.clone(),
                is_stopped: Arc::clone(&self.is_stopped),
            };
            self.writer.push(Queue::Urgent, Box::new(next));
        }
        Box::pin(async { Ok(()) })
    }

    fn rows(&self) -> usize {
        0
    }

    fn finish(self: Box<Self>, _: Result<(), StoreError>) {}
}

/// Without that, results would wait in memory until the end of the load.
#[tokio::test]
async fn urgent_work_without_end_leaves_turns_for_the_rest() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let is_stopped = Arc::new(AtomicBool::new(false));
    let endless = Endless {
        writer: store.writer.clone(),
        is_stopped: Arc::clone(&is_stopped),
    };
    store.writer.push(Queue::Urgent, Box::new(endless));
    for (queue, node) in [Queue::Accept, Queue::Record, Queue::Other]
        .into_iter()
        .zip(1..)
    {
        let write = timeout(Duration::from_secs(5), add(&store, queue, node));
        write.await.expect("the write has its turn").unwrap();
    }
    is_stopped.store(true, Ordering::Relaxed);
}

#[tokio::test]
async fn a_write_that_panics_fails_alone() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let hold = Hold::start(&store, Queue::Other).await;
    let writes = (1..=5).map(|node| {
        let store = store.clone();
        tokio::spawn(async move {
            if node != 3 {
                return add(&store, Queue::Other, node).await;
            }
            // It has changed something before.
            let write = store.writer.run(Queue::Other, (), |(), connection| {
                Box::pin(async {
                    connection.execute("DELETE FROM nodes").await?;
                    panic!("this write has a mistake")
                })
            });
            write.await
        })
    });
    let writes: Vec<_> = writes.collect();
    settle().await;
    assert_eq!(store.writer.waiting(Queue::Other), 5);
    hold.end().await;
    for (write, node) in writes.into_iter().zip(1..) {
        let result = write.await.unwrap();
        if node == 3 {
            assert!(matches!(result, Err(StoreError::Panicked)), "{result:?}");
        } else {
            result.unwrap();
        }
    }
    let mut connection = database.connect().await;
    // With the one of the store.
    let nodes = number(&mut connection, "SELECT count(*) FROM nodes").await;
    assert_eq!(nodes, 5);
}

#[tokio::test]
async fn a_write_that_the_database_refuses_fails_alone() {
    let database = TestDatabase::new();
    let store = database.open().await;
    add(&store, Queue::Other, 3).await.unwrap();
    let hold = Hold::start(&store, Queue::Other).await;
    let writes = (1..=5).map(|node| {
        let store = store.clone();
        tokio::spawn(async move { add(&store, Queue::Other, node).await })
    });
    let writes: Vec<_> = writes.collect();
    settle().await;
    assert_eq!(store.writer.waiting(Queue::Other), 5);
    hold.end().await;
    for (write, node) in writes.into_iter().zip(1..) {
        let result = write.await.unwrap();
        if node == 3 {
            assert!(matches!(result, Err(StoreError::Refused(_))), "{result:?}");
        } else {
            result.unwrap();
        }
    }
}

/// The disk of the database is full, so the other writes would fail one after the other.
#[tokio::test]
async fn a_database_that_cannot_write_fails_the_transaction_once() {
    const WRITES: usize = 20;
    let database = TestDatabase::new();
    let store = database.open().await;
    let (limit, write) = match store.engine {
        Engine::Sqlite => (
            "PRAGMA max_page_count = 1",
            "INSERT INTO idempotency_keys VALUES (randomblob(16), zeroblob(1000000), x'00', 1)",
        ),
        Engine::Postgres => (
            "SELECT 1",
            "DO 'BEGIN RAISE EXCEPTION ''the disk is full'' USING ERRCODE = ''53100''; END'",
        ),
    };
    let limit = store.writer.run(Queue::Other, limit, |limit, connection| {
        Box::pin(async move { connection.execute(*limit).await.map(|_| ()) })
    });
    limit.await.unwrap();
    let hold = Hold::start(&store, Queue::Other).await;
    let tried = Arc::new(Mutex::new(0));
    let writes = (0..WRITES).map(|_| {
        let (store, tried) = (store.clone(), Arc::clone(&tried));
        tokio::spawn(async move {
            let input = (tried, write);
            let run = store
                .writer
                .run(Queue::Other, input, |(tried, write), connection| {
                    *tried.lock().unwrap() += 1;
                    Box::pin(async move { connection.execute(*write).await.map(|_| ()) })
                });
            run.await
        })
    });
    let writes: Vec<_> = writes.collect();
    settle().await;
    assert_eq!(store.writer.waiting(Queue::Other), WRITES);
    hold.end().await;
    for write in writes {
        let error = write.await.unwrap().unwrap_err();
        assert!(!error.is_hopeless(), "{error}");
        let error = error.to_string();
        assert!(error.contains("full"), "{error}");
    }
    assert_eq!(*tried.lock().unwrap(), 1);
}

#[tokio::test]
async fn too_many_writes_are_refused() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let hold = Hold::start(&store, Queue::Other).await;
    let writes = (0..4096).map(|_| {
        let store = store.clone();
        let nothing = move || async move {
            let write = store
                .writer
                .run(Queue::Other, (), |(), _| Box::pin(async { Ok(()) }));
            write.await
        };
        tokio::spawn(nothing())
    });
    let writes: Vec<_> = writes.collect();
    while store.writer.waiting(Queue::Other) < 4096 {
        settle().await;
    }
    let refused = add(&store, Queue::Other, 1).await;
    assert!(matches!(refused, Err(StoreError::Busy)), "{refused:?}");
    hold.end().await;
    for write in writes {
        write.await.unwrap().unwrap();
    }
    add(&store, Queue::Other, 1).await.unwrap();
}

#[tokio::test]
async fn the_writes_that_wait_come_before_the_end() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let hold = Hold::start(&store, Queue::Record).await;
    let write = tokio::spawn({
        let store = store.clone();
        async move { add(&store, Queue::Record, 1).await }
    });
    settle().await;
    let close = tokio::spawn({
        let store = store.clone();
        async move { store.close().await }
    });
    settle().await;
    hold.end().await;
    write.await.unwrap().unwrap();
    close.await.unwrap();
    let late = add(&store, Queue::Other, 2).await;
    assert!(matches!(late, Err(StoreError::Database(_))), "{late:?}");
}

/// Two nodes that lock the same rows in another order. SQLite has no such conflicts.
#[tokio::test]
async fn postgres_transactions_that_wait_for_each_other_run_again() {
    let database = TestDatabase::new();
    let stores = [database.open().await, database.open().await];
    if stores[0].engine == Engine::Sqlite {
        return;
    }
    add(&stores[0], Queue::Other, 1).await.unwrap();
    add(&stores[0], Queue::Other, 2).await.unwrap();
    let rounds = [[1, 2], [2, 1]]
        .into_iter()
        .zip(&stores)
        .map(|(nodes, store)| {
            store.writer.run(Queue::Other, nodes, |nodes, connection| {
                Box::pin(async move {
                    for node in nodes {
                        let query = "UPDATE nodes SET lease_until = lease_until + 1 WHERE id = $1";
                        sqlx::query(query)
                            .bind(*node)
                            .execute(&mut *connection)
                            .await?;
                        connection.execute("SELECT pg_sleep(0.1)").await?;
                    }
                    Ok(())
                })
            })
        });
    for result in futures_util::future::join_all(rounds).await {
        result.unwrap();
    }
    let mut connection = database.connect().await;
    let query = "SELECT CAST(sum(lease_until) AS BIGINT) FROM nodes WHERE id < 3";
    assert_eq!(number(&mut connection, query).await, 6);
}

#[tokio::test]
async fn many_requests_share_a_transaction() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let hold = Hold::start(&store, Queue::Accept).await;
    let requests = (0..500).map(|_| {
        let store = store.clone();
        let message = Arc::new(message([user("ann")]));
        tokio::spawn(async move { accept(&store, &[message]).await })
    });
    let requests: Vec<_> = requests.collect();
    settle().await;
    // One write takes all of them at its turn.
    assert_eq!(store.writer.waiting(Queue::Accept), 1);
    hold.end().await;
    for request in requests {
        request.await.unwrap();
    }
    let mut connection = database.connect().await;
    let query = "SELECT count(*) FROM open_messages";
    assert_eq!(number(&mut connection, query).await, 500);
}
