//! Tests of both databases. `TEST_DATABASE_URL` names a PostgreSQL server, and SQLite is used without
//! it.

mod accept;
mod campaigns;
mod fallback;
mod load;
mod nodes;
mod plans;
mod reading;
mod record;
mod records;
mod sending;
mod stop;
mod take;
mod unreadable;
mod writer;

use std::{sync::Arc, time::Duration};

use sqlx::{AnyConnection, AssertSqlSafe, Executor, Row};
use tokio::{sync::Notify, task::JoinHandle};

use super::{
    Accepted, Engine, NewMessage, NewWait, Partial, Queue, Results, Store, StoreError,
    testing::TestDatabase,
};
use crate::{
    message::{Message, Recipient},
    model::{Millis, ProviderKind, now},
    reason::Reason,
    story::{Entry, Story},
};

/// The first column of a query that answers with one row, or `None` for `NULL`.
async fn text(connection: &mut AnyConnection, query: &str) -> Option<String> {
    let query = AssertSqlSafe(query.to_owned());
    let row = connection.fetch_one(query).await.unwrap();
    row.get(0)
}

async fn number(connection: &mut AnyConnection, query: &str) -> i64 {
    let query = AssertSqlSafe(query.to_owned());
    connection.fetch_one(query).await.unwrap().get(0)
}

/// Makes the database refuse such new or changed rows of a table. `condition` names their columns with
/// `new.`
async fn refuse(store: &Store, connection: &mut AnyConnection, table: &str, condition: &str) {
    let statements = match store.engine {
        Engine::Sqlite => ["INSERT", "UPDATE"].map(|change| {
            format!(
                "CREATE TRIGGER refuse_{change} BEFORE {change} ON {table} WHEN {condition}
                 BEGIN SELECT raise(ABORT, 'refused'); END"
            )
        }),
        Engine::Postgres => [
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE check_violation; END $$"
                .into(),
            format!(
                "CREATE TRIGGER refuse BEFORE INSERT OR UPDATE ON {table}
                 FOR EACH ROW WHEN ({condition}) EXECUTE FUNCTION refuse()"
            ),
        ],
    };
    for statement in statements {
        connection.execute(AssertSqlSafe(statement)).await.unwrap();
    }
}

/// Accepts messages with the lease of this node.
async fn accept(store: &Store, messages: &[Arc<Message>]) {
    accept_as(store, messages, true).await;
}

async fn accept_as(store: &Store, messages: &[Arc<Message>], is_leased: bool) {
    let messages = messages.iter().map(|message| NewMessage {
        message: Arc::clone(message),
        waits_for: (!is_leased).then_some((now(), Reason::ServerBusy)),
    });
    let accepted = store.accept_now(messages.collect(), None).await;
    assert_eq!(accepted.unwrap(), Accepted::Stored);
}

/// A first try that has to wait, for a message whose lease this node has.
fn new_wait(message: &Arc<Message>, user: &str, device: &str, due_at: Millis) -> NewWait {
    let mut story = Story::default();
    story.push(Entry::waiting(now(), Reason::SpeedLimit, Some(due_at)));
    NewWait {
        message: Arc::clone(message),
        user: user.into(),
        device: device.into(),
        provider: Some(ProviderKind::Fcm),
        due_at,
        reason: Reason::SpeedLimit,
        tries: 1,
        story,
        was_waiting: false,
    }
}

/// Lets the first recipient of each message wait, and gives up the lease as if there were no others.
async fn store_waits(store: &Store, messages: &[Arc<Message>], due_at: Millis) {
    let waits = messages.iter().map(|message| {
        let Recipient { user, device } = &message.recipients[0];
        new_wait(message, user, device.as_deref().unwrap_or_default(), due_at)
    });
    let done = messages.iter().map(|message| Partial {
        message: Arc::clone(message),
        deliveries: Vec::new(),
        were_waiting: false,
        gives_up_lease: true,
    });
    let results = Results {
        waits: waits.collect(),
        partial: done.collect(),
        ..Results::default()
    };
    assert_eq!(store.record_now(results).await.unwrap().lost, []);
}

/// A transaction that lasts until it is ended, so that all others of its queue wait.
struct Hold {
    end: Arc<Notify>,
    write: JoinHandle<Result<(), StoreError>>,
}

impl Hold {
    async fn start(store: &Store, queue: Queue) -> Self {
        let (started, end) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let write = tokio::spawn({
            let (writer, input) = (
                store.writer.clone(),
                (Arc::clone(&started), Arc::clone(&end)),
            );
            async move {
                let write = writer.run(queue, input, |(started, end), _| {
                    Box::pin(async move {
                        started.notify_one();
                        end.notified().await;
                        Ok(())
                    })
                });
                write.await
            }
        });
        started.notified().await;
        Self { end, write }
    }

    async fn end(self) {
        self.end.notify_one();
        self.write.await.unwrap().unwrap();
    }
}

/// Lets the other tasks of the test run until they wait for something.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// Lets the transactions of this PostgreSQL database wait before `change` until [`go_on`].
async fn pause_before(connection: &mut AnyConnection, change: &str) {
    let pause = format!(
        "CREATE FUNCTION pause() RETURNS trigger LANGUAGE plpgsql AS \
         'BEGIN PERFORM pg_advisory_xact_lock(1); RETURN NEW; END'; \
         CREATE TRIGGER pause BEFORE {change} EXECUTE FUNCTION pause(); \
         SELECT pg_advisory_lock(1)"
    );
    connection.execute(AssertSqlSafe(pause)).await.unwrap();
}

async fn go_on(connection: &mut AnyConnection) {
    let unlock = connection.execute("SELECT pg_advisory_unlock(1)");
    unlock.await.unwrap();
}

/// Waits until so many transactions of this PostgreSQL database wait for a lock.
async fn blocked(connection: &mut AnyConnection, count: i64) {
    let query = "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'";
    let wait = async { while number(connection, query).await != count {} };
    let wait = tokio::time::timeout(Duration::from_secs(10), wait);
    wait.await.expect("no transaction waits for a lock");
}

/// A container can have a read-only file system besides the folder of the database.
#[tokio::test]
async fn no_connection_needs_a_folder_for_temporary_files() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine == Engine::Postgres {
        return;
    }
    let mut in_memory = Vec::new();
    for pool in [&store.readers, &store.urgent_loader, &store.loader] {
        let mut connection = pool.acquire().await.unwrap();
        in_memory.push(number(&mut connection, "PRAGMA temp_store").await == 2);
    }
    let mut writer = store.writer.connect().await;
    in_memory.push(number(&mut writer, "PRAGMA temp_store").await == 2);
    assert_eq!(in_memory, [true; 4]);
}

#[tokio::test]
async fn a_node_joins_and_leaves() {
    let database = TestDatabase::new();
    let first = database.open().await;
    let second = database.open().await;
    assert_ne!(first.lease().node(), second.lease().node());
    first.ping().await.unwrap();

    let nodes = async || {
        let mut connection = database.connect().await;
        let query = sqlx::query("SELECT count(*) FROM nodes");
        let row = query.fetch_one(&mut connection).await.unwrap();
        row.get::<i64, _>(0)
    };
    assert_eq!(nodes().await, 2);
    first.leave().await.unwrap();
    assert_eq!(nodes().await, 1);
    first.close().await;
    let error = first.ping().await.unwrap_err();
    assert!(matches!(error, StoreError::Database(_)), "{error}");
}
