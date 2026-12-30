use std::{sync::Arc, time::Duration};

use sqlx::{AnyConnection, Row};

use super::{accept, accept_as, number, store_waits, text};
use crate::{
    message::Message,
    model::{EventBatchId, Lane, NodeId, Status, millis, now},
    reason::Reason,
    shutdown::Shutdown,
    store::{
        Engine, Finished, NewMessage, Results, Store, StoreError, StoreOptions, nodes::GRACE,
        rows::Rows, sql, testing::TestDatabase,
    },
    telemetry::Metrics,
    testing::{ended, message, user_device},
    webhooks::{EventBuilder, EventQueue},
};

const LEASED: &str = "SELECT (SELECT count(*) FROM open_messages WHERE lease IS NOT NULL) \
                      + (SELECT count(*) FROM waiting WHERE lease IS NOT NULL) \
                      + (SELECT count(*) FROM event_batches WHERE lease IS NOT NULL) \
                      + (SELECT count(*) FROM chores WHERE lease IS NOT NULL)";

fn messages(count: usize) -> Vec<Arc<Message>> {
    let messages = (0..count).map(|_| Arc::new(message([user_device("ann", "phone")])));
    messages.collect()
}

/// The lease of a node ended long ago, and it did not notice.
async fn forget(connection: &mut AnyConnection, node: NodeId) {
    let update = sqlx::query("UPDATE nodes SET lease_until = $1 WHERE id = $2")
        .bind(now() - millis(GRACE) - 1000)
        .bind(node);
    update.execute(connection).await.unwrap();
}

/// Gives the node a row in each table: a message, a wait, a batch of events and a chore.
async fn work(store: &Store, connection: &mut AnyConnection) {
    let all = messages(4);
    accept(store, &all).await;
    store_waits(store, &all[..2], now()).await;
    assert_eq!(
        store.take_waiting_now(Lane::Direct, 1).await.unwrap().len(),
        1
    );
    let reason = Some(Reason::NoDevice);
    let results = Results {
        finished: vec![Finished {
            message: Arc::clone(&all[2]),
            finished_at: now(),
            deliveries: vec![ended("ann", "phone", Status::Failed, reason)],
        }],
        keeps_events: true,
        ..Results::default()
    };
    assert_eq!(store.record_now(results).await.unwrap().events.len(), 1);
    let chore = sqlx::query("INSERT INTO chores (name, lease, due_at) VALUES ('prune', $1, 1)");
    let node = store.lease().node();
    chore.bind(node).execute(connection).await.unwrap();
}

#[tokio::test]
async fn the_work_of_a_node_that_stopped_is_released() {
    let database = TestDatabase::new();
    let (dead, store) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    work(&dead, &mut connection).await;
    accept(&store, &messages(1)).await;
    // While a lease is valid, and for some time after that, nothing happens.
    assert_eq!(store.take_over().await.unwrap(), 0);
    let update = sqlx::query("UPDATE nodes SET lease_until = $1 WHERE id = $2")
        .bind(now() - millis(GRACE) + 2000)
        .bind(dead.lease().node());
    update.execute(&mut connection).await.unwrap();
    assert_eq!(store.take_over().await.unwrap(), 0);
    assert_eq!(number(&mut connection, LEASED).await, 5);

    forget(&mut connection, dead.lease().node()).await;
    assert_eq!(store.take_over().await.unwrap(), 4);
    // Only the message of the other node is left.
    assert_eq!(number(&mut connection, LEASED).await, 1);
    let nodes = "SELECT count(*) FROM nodes";
    assert_eq!(number(&mut connection, nodes).await, 1);
    let taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(
        taken[0].story.entries()[0].reason,
        Some(Reason::NodeStopped.into())
    );
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(waits.len(), 2);
    let is_released = |wait: &crate::store::DueWait| {
        let last = wait.story.entries().last().unwrap();
        last.reason == Some(Reason::NodeStopped.into())
    };
    assert_eq!(waits.iter().filter(|wait| is_released(wait)).count(), 1);
    let due = "SELECT count(*) FROM event_batches WHERE due_at > 1";
    assert_eq!(number(&mut connection, due).await, 1);
}

/// More rows than a page has, and than a transaction.
#[tokio::test]
async fn a_takeover_reads_all_pages() {
    let database = TestDatabase::new();
    let (dead, store) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    let all = messages(11_000);
    for (position, chunk) in all.chunks(1000).enumerate() {
        accept_as(&dead, chunk, position != 3).await;
        if position < 6 && position != 3 {
            store_waits(&dead, chunk, now()).await;
            let taken = dead.take_waiting_now(Lane::Direct, 1000).await.unwrap();
            assert_eq!(taken.len(), 1000);
        }
    }
    forget(&mut connection, dead.lease().node()).await;
    assert_eq!(store.take_over().await.unwrap(), 10_000);
    assert_eq!(number(&mut connection, LEASED).await, 0);
}

/// A node that lost its lease without noticing looks for due events. Nobody would release what it takes.
#[tokio::test]
async fn a_node_without_a_lease_takes_no_events() {
    let database = TestDatabase::new();
    let (dead, store) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    let id = EventBatchId::new();
    let insert = sqlx::query(
        "INSERT INTO event_batches (id, webhook, lane, tries, due_at, event_count, body) \
         VALUES ($1, 'main', 1, 0, 1, 1, '{}')",
    );
    let insert = insert.bind(id.0.to_vec()).execute(&mut connection);
    insert.await.unwrap();
    forget(&mut connection, dead.lease().node()).await;
    assert_eq!(store.take_over().await.unwrap(), 0);

    let taken = dead.take_events("main", 9).await.unwrap();
    // It renews its lease under a new number, with which it cannot store how the batch ended.
    let update = sqlx::query("UPDATE event_batches SET due_at = 1");
    update.execute(&mut connection).await.unwrap();
    assert_eq!(store.take_over().await.unwrap(), 0);
    let next = store.take_events("main", 9).await.unwrap();
    assert_eq!((taken.len(), next.len()), (0, 1));
}

/// The node that took over stopped as well.
#[tokio::test]
async fn an_interrupted_takeover_goes_on() {
    let database = TestDatabase::new();
    let (dead, store) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    accept(&dead, &messages(2)).await;
    let retire = sqlx::query("UPDATE nodes SET lease_until = 0 WHERE id = $1");
    let retire = retire.bind(dead.lease().node());
    retire.execute(&mut connection).await.unwrap();
    assert_eq!(store.next_due().await.unwrap().lease_until, Some(0));
    assert_eq!(store.take_over().await.unwrap(), 2);
    assert!(store.next_due().await.unwrap().lease_until > Some(now()));
}

/// A transaction of the old node ends after its lease. Its messages must not stay behind.
#[tokio::test]
async fn a_takeover_waits_for_the_last_transaction_of_a_node() {
    let database = TestDatabase::new();
    let (dead, store) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    let node = dead.lease().node();
    forget(&mut connection, node).await;
    let mut late = database.connect().await;
    let begin = store.engine.begin_write();
    sqlx::query(begin).execute(&mut late).await.unwrap();
    let message = &messages(1)[0];
    let rows = Rows::of([(
        message.id.hex(),
        "shop",
        1,
        None::<&str>,
        1,
        &message.recipients,
        1,
        None::<&str>,
        1,
        message.expires_at,
        &message.content,
        None::<&str>,
        None::<&str>,
    )]);
    let insert = sqlx::query(sql::ACCEPT.text(store.engine))
        .bind(rows.text())
        .bind(node);
    let inserted = insert.execute(&mut late).await.unwrap();
    assert_eq!(inserted.rows_affected(), 1);

    let takeover = tokio::spawn(async move { store.take_over().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!takeover.is_finished());
    sqlx::query("COMMIT").execute(&mut late).await.unwrap();
    assert_eq!(takeover.await.unwrap().unwrap(), 1);
}

/// After the takeover, nothing that the old node does can get its lease.
#[tokio::test]
async fn a_node_begins_again_when_its_lease_is_lost() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    let old = store.lease().node();
    store.renew().await.unwrap();
    assert_eq!((store.lease().node(), store.lease().nodes()), (old, 2));
    let all = messages(3);
    accept(&store, &all[..1]).await;
    accept_as(&store, &all[1..2], false).await;
    forget(&mut connection, old).await;
    // Without a takeover, the same number goes on.
    store.renew().await.unwrap();
    assert_eq!(store.lease().node(), old);
    forget(&mut connection, old).await;
    assert_eq!(other.take_over().await.unwrap(), 1);

    let new = NewMessage {
        message: Arc::clone(&all[2]),
        waits_for: None,
    };
    assert!(store.accept_now(vec![new], None).await.is_err());
    assert_eq!(
        store
            .take_messages_now(Lane::Direct, 10)
            .await
            .unwrap()
            .len(),
        0
    );
    let lost = tokio::spawn({
        let store = store.clone();
        async move { store.lease().lost(old).await }
    });
    store.renew().await.unwrap();
    lost.await.unwrap();
    assert_ne!(store.lease().node(), old);
    // What was meant for the old number does not get the new one.
    let new = NewMessage {
        message: Arc::clone(&all[2]),
        waits_for: None,
    };
    assert!(store.accept(old, vec![new], None).await.is_err());
    let taken = store.take_messages(old, Lane::Direct, 10).await.unwrap();
    assert_eq!(taken.len(), 0);
    assert_eq!(
        store
            .take_messages_now(Lane::Direct, 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn a_node_keeps_its_lease_until_it_is_told_to_stop() {
    let database = TestDatabase::new();
    let lease_duration = Duration::from_millis(900);
    let options = StoreOptions {
        lease_duration,
        events: EventBuilder::default(),
        metrics: Metrics::default(),
    };
    let store = database.open_with(options).await.unwrap();
    let node = store.lease().node();
    let shutdown = Shutdown::default();
    let keep = tokio::spawn({
        let (store, shutdown) = (store.clone(), shutdown.clone());
        async move { store.keep_lease(shutdown).await }
    });
    tokio::time::sleep(lease_duration * 2).await;
    assert!(store.lease().allows_tries());
    assert_eq!(store.lease().node(), node);
    assert!(store.next_due().await.unwrap().lease_until > Some(now()));
    // It also gives back what was stored for nobody.
    drop(store.unclaimed.accepting(vec![accept_one(&store).await]));
    while store
        .take_messages_now(Lane::Direct, 10)
        .await
        .unwrap()
        .is_empty()
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    shutdown.stop.cancel();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!keep.is_finished());
    shutdown.abort.cancel();
    keep.await.unwrap();
}

async fn accept_one(store: &Store) -> crate::model::MessageId {
    let messages = messages(1);
    accept(store, &messages).await;
    messages[0].id
}

#[tokio::test]
async fn a_node_gives_everything_back_when_it_leaves() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    work(&store, &mut connection).await;
    store.leave().await.unwrap();
    assert_eq!(number(&mut connection, LEASED).await, 0);
    let story = "SELECT story FROM open_messages WHERE due_at IS NOT NULL";
    let story = text(&mut connection, story).await.unwrap();
    assert!(story.contains("server_restarted"), "{story}");
    let nodes = sqlx::query("SELECT id FROM nodes");
    let nodes = nodes.fetch_all(&mut connection).await.unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].get::<i64, _>(0), other.lease().node());
    // A second time, there is nothing to do.
    store.leave().await.unwrap();
}

#[tokio::test]
async fn a_node_with_a_wrong_clock_is_not_ready() {
    let database = TestDatabase::new();
    let store = database.open().await;
    store.renew().await.unwrap();
    let difference = store.lease().clock_difference();
    // Only PostgreSQL has a clock of its own, which here is the one of this machine.
    assert!(difference.abs() < 1000, "{difference}");
    if store.engine == Engine::Sqlite {
        assert_eq!(difference, 0);
    }
    store.ping().await.unwrap();
    store.lease().set_clock_difference(-2600);
    let error = store.ping().await.unwrap_err();
    assert!(matches!(error, StoreError::Clock(-2600)), "{error}");
}
