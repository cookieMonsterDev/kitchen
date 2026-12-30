use std::{collections::BTreeSet, sync::Arc, time::Duration};

use kitchen_telemetry::testing::Logs;
use sqlx::Executor;
use tokio::time::timeout;

use super::{accept, accept_as, number, refuse, store_waits, text};
use crate::{
    message::Message,
    model::{Lane, MessageId, ReplaceId, now},
    reason::Reason,
    store::{
        DueWait, Held, NextDue,
        rows::Rows,
        sql,
        take::{QueueState, Release},
        testing::TestDatabase,
        writer::testing::LostAnswer,
    },
    story::Entry,
    telemetry::QueueKind,
    testing::{message, urgent_message, user, user_device},
};

fn messages(count: usize) -> Vec<Arc<Message>> {
    let messages = (0..count).map(|_| Arc::new(message([user_device("ann", "phone")])));
    messages.collect()
}

fn ids(messages: &[Arc<Message>]) -> BTreeSet<MessageId> {
    messages.iter().map(|message| message.id).collect()
}

fn reasons(entries: &[Entry]) -> Vec<&str> {
    let reasons = entries.iter().map(|entry| entry.reason.as_ref().unwrap());
    reasons.map(|reason| reason.code()).collect()
}

fn held(messages: &[Arc<Message>]) -> Held {
    Held {
        messages: messages.iter().map(|message| message.id).collect(),
        waits: Vec::new(),
    }
}

fn held_waits(waits: &[DueWait]) -> Held {
    let waits = waits
        .iter()
        .map(|wait| (wait.message.id, wait.user.clone(), wait.device.clone()));
    Held {
        messages: Vec::new(),
        waits: waits.collect(),
    }
}

#[tokio::test]
async fn the_lanes_and_the_limit_are_kept() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let urgent = [urgent_message([user("ann")])];
    accept_as(&store, &urgent, false).await;
    accept_as(&store, &messages(3), false).await;
    let take = async |lane, limit| store.take_messages_now(lane, limit).await.unwrap().len();
    assert_eq!(take(Lane::Campaign, 10).await, 0);
    assert_eq!(take(Lane::Direct, 2).await, 2);
    assert_eq!(take(Lane::Urgent, 10).await, 1);
    assert_eq!(take(Lane::Direct, 2).await, 1);
    assert_eq!(take(Lane::Direct, 2).await, 0);
}

#[tokio::test]
async fn what_is_due_later_is_not_taken() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = messages(2);
    accept(&store, &messages).await;
    let due = now() + 60_000;
    store_waits(&store, &messages[..1], due).await;
    store_waits(&store, &messages[1..], now()).await;
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].message.id, messages[1].id);
    let expected = NextDue {
        waiting: Some(due),
        lease_until: store.next_due().await.unwrap().lease_until,
        ..NextDue::default()
    };
    assert_eq!(store.next_due().await.unwrap(), expected);
}

#[tokio::test]
async fn a_wait_has_all_that_its_delivery_needs() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let replace_id = ReplaceId::of(&"shop".into(), "order-1");
    let sent = Arc::new(Message {
        category: Some("orders".into()),
        replace_id: Some(replace_id),
        traceparent: Some("00-a-b-01".into()),
        ..message([user_device("ann", "phone"), user("bob")])
    });
    accept(&store, &[Arc::clone(&sent)]).await;
    store_waits(&store, &[Arc::clone(&sent)], now()).await;
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    let [wait] = &*waits else {
        panic!("{waits:?}");
    };
    assert_eq!(
        (&*wait.user, &*wait.device, wait.tries),
        ("ann", "phone", 1)
    );
    assert_eq!(reasons(wait.story.entries()), ["speed_limit"]);
    let message = &wait.message;
    assert_eq!((message.id, &message.app), (sent.id, &sent.app));
    assert_eq!((message.lane, message.urgency), (sent.lane, sent.urgency));
    assert_eq!(message.category, sent.category);
    assert_eq!(message.replace_id, sent.replace_id);
    assert_eq!(message.expires_at, sent.expires_at);
    assert_eq!(message.recipients, [user_device("ann", "phone")]);
    assert_eq!(message.content.title, sent.content.title);
    assert_eq!(message.traceparent, sent.traceparent);
    // Nothing of this delivery has ended before.
    assert!(!message.is_partial);
}

/// Both nodes take in small steps, as often as they can.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_nodes_never_take_the_same_row() {
    const COUNT: usize = 2000;
    let database = TestDatabase::new();
    let stores = [database.open().await, database.open().await];
    let messages = messages(COUNT);
    for messages in messages.chunks(500) {
        accept_as(&stores[0], messages, false).await;
    }

    let takes = stores
        .iter()
        .flat_map(|store| [store.clone(), store.clone()]);
    let takes = takes.map(|store| {
        tokio::spawn(async move {
            let mut taken = Vec::new();
            loop {
                let messages = store.take_messages_now(Lane::Direct, 30).await.unwrap();
                if messages.is_empty() {
                    return (store, taken);
                }
                taken.extend(messages.into_iter().map(Arc::new));
            }
        })
    });
    let takes: Vec<_> = takes.collect();
    let mut all = Vec::new();
    for take in takes {
        let (store, taken) = take.await.unwrap();
        // The same again for deliveries that wait.
        for messages in taken.chunks(500) {
            store_waits(&store, messages, now()).await;
        }
        all.extend(taken);
    }
    assert_eq!((all.len(), ids(&all)), (COUNT, ids(&messages)));

    let takes = stores
        .iter()
        .flat_map(|store| [store.clone(), store.clone()]);
    let takes = takes.map(|store| {
        tokio::spawn(async move {
            let mut taken = Vec::new();
            loop {
                let waits = store.take_waiting_now(Lane::Direct, 30).await.unwrap();
                if waits.is_empty() {
                    return taken;
                }
                taken.extend(waits.into_iter().map(|wait| wait.message));
            }
        })
    });
    let takes: Vec<_> = takes.collect();
    let mut all = Vec::new();
    for take in takes {
        all.extend(take.await.unwrap());
    }
    assert_eq!((all.len(), ids(&all)), (COUNT, ids(&messages)));
}

#[tokio::test]
async fn what_is_released_is_due_at_once_with_the_reason() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    let messages = messages(2);
    accept(&store, &messages).await;
    store_waits(&store, &messages[1..], now()).await;
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    let held = Held {
        messages: vec![messages[0].id],
        ..held_waits(&waits)
    };
    // Another node cannot release them.
    other
        .release_now(held.clone(), Reason::NodeStopped)
        .await
        .unwrap();
    assert_eq!(
        other
            .take_messages_now(Lane::Direct, 10)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        other
            .take_waiting_now(Lane::Direct, 10)
            .await
            .unwrap()
            .len(),
        0
    );

    store
        .release_now(held, Reason::ServerRestarted)
        .await
        .unwrap();
    let taken = other.take_messages_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(reasons(taken[0].story.entries()), ["server_restarted"]);
    let mut connection = database.connect().await;
    let reason = "SELECT reason FROM waiting";
    assert_eq!(
        text(&mut connection, reason).await.unwrap(),
        "server_restarted"
    );
    let waits = other.take_waiting_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(
        reasons(waits[0].story.entries()),
        ["speed_limit", "server_restarted"]
    );
    // A second time adds to the story.
    let held = held_waits(&waits);
    other.release_now(held, Reason::NodeStopped).await.unwrap();
    other
        .release_now(self::held(&messages[..1]), Reason::NodeStopped)
        .await
        .unwrap();
    let taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(
        reasons(taken[0].story.entries()),
        ["server_restarted", "node_stopped"]
    );
}

/// After a take whose answer was lost, the next one gives what the first one could not.
#[tokio::test]
async fn a_take_without_an_answer_loses_nothing() {
    for answer in LostAnswer::ALL {
        let database = TestDatabase::new();
        let store = database.open().await;
        let messages = messages(3);
        accept_as(&store, &messages, false).await;
        store.writer.lose_answer(0, answer);
        assert!(store.take_messages_now(Lane::Direct, 2).await.is_err());
        let taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
        let taken: Vec<_> = taken.into_iter().map(Arc::new).collect();
        assert_eq!((taken.len(), ids(&taken)), (3, ids(&messages)));

        store_waits(&store, &taken, now()).await;
        store.writer.lose_answer(0, answer);
        assert!(store.take_waiting_now(Lane::Direct, 2).await.is_err());
        let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
        assert_eq!(waits.len(), 3);
        assert!(store.unclaimed.is_empty());
        assert!(
            store
                .take_waiting_now(Lane::Direct, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

/// The answer of a take was lost, but its commit is still on its way.
#[tokio::test]
async fn a_take_waits_for_the_end_of_the_one_before() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = messages(2);
    accept_as(&store, &messages, false).await;
    let mut late = database.connect().await;
    let begin = store.engine.begin_write();
    late.execute(begin).await.unwrap();
    let take = sqlx::query(sql::TAKE_DIRECT_MESSAGES.text(store.engine))
        .bind(store.lease().node())
        .bind(now())
        .bind(10_i64);
    assert_eq!(take.fetch_all(&mut late).await.unwrap().len(), 2);
    let mut claim = store.unclaimed.taken_messages(Lane::Direct);
    claim.rows = held(&messages);
    drop(claim);

    let next = tokio::spawn({
        let store = store.clone();
        async move { store.take_messages_now(Lane::Direct, 10).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!next.is_finished());
    late.execute("COMMIT").await.unwrap();
    assert_eq!(next.await.unwrap().unwrap().len(), 2);
}

/// The caller of the take that released a row is gone, but another take has the row already.
#[tokio::test]
async fn a_row_that_was_released_and_taken_again_stays_taken() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = messages(1);
    accept(&store, &messages).await;
    let mut claim = store.unclaimed.taken_messages(Lane::Direct);
    claim.rows = held(&messages);
    drop(claim);

    let mut first = Box::pin(store.take_messages_now(Lane::Direct, 0));
    assert!(futures_util::poll!(&mut first).is_pending());
    let second = store.take_messages_now(Lane::Direct, 1).await.unwrap();
    assert_eq!(second.len(), 1);
    // Its result waits here, and nobody asks for it any more.
    drop(first);
    let third = store.take_messages_now(Lane::Direct, 1).await.unwrap();
    assert_eq!(third.len(), 0, "the second one still sends it");
}

/// Without the next take of this node, others get them.
#[tokio::test]
async fn rows_that_were_taken_for_nobody_are_released() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    let messages = messages(2);
    accept_as(&store, &messages, false).await;
    store.writer.lose_answer(0, LostAnswer::Stored);
    assert!(store.take_messages_now(Lane::Direct, 10).await.is_err());
    assert!(
        other
            .take_messages_now(Lane::Direct, 10)
            .await
            .unwrap()
            .is_empty()
    );
    store.release_unclaimed().await.unwrap();
    assert!(store.unclaimed.is_empty());
    let taken = other.take_messages_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(taken.len(), 2);
    assert_eq!(reasons(taken[0].story.entries()), ["server_busy"; 2]);
}

#[tokio::test]
async fn a_release_without_an_answer_is_repeated() {
    for answer in LostAnswer::ALL {
        let database = TestDatabase::new();
        let store = database.open().await;
        let messages = messages(2);
        accept(&store, &messages).await;
        store.writer.lose_answer(0, answer);
        store
            .release_now(held(&messages), Reason::ServerRestarted)
            .await
            .unwrap();
        let taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
        assert_eq!(taken.len(), 2);
        assert_eq!(reasons(taken[0].story.entries()), ["server_restarted"]);
    }
}

/// This node may have taken the rows again before it repeats a release.
#[tokio::test]
async fn a_repeated_release_does_not_take_rows_away() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = messages(1);
    accept(&store, &messages).await;
    let node = store.lease().node();
    let release = Release::new(store.engine, sql::RELEASE, node, Reason::ServerRestarted);
    let ids = Rows::of(messages.iter().map(|message| message.id.hex()));
    let mut connection = store.writer.connect().await;
    assert_eq!(release.run(&mut connection, &ids, false).await.unwrap(), 1);
    drop(connection);
    assert_eq!(
        store
            .take_messages_now(Lane::Direct, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    let mut connection = store.writer.connect().await;
    assert_eq!(release.run(&mut connection, &ids, true).await.unwrap(), 0);
}

/// All that the node gives back would have its lease until it stops.
#[tokio::test]
async fn a_row_that_cannot_be_released_stops_no_other_release() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = (0..5).map(|_| Arc::new(message([user_device("eve", "phone")])));
    let messages: Vec<_> = messages.collect();
    accept(&store, &messages).await;
    store_waits(&store, &messages, now()).await;
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    let held = held_waits(&waits);
    let change = sqlx::query("UPDATE waiting SET tries = 7 WHERE message_id = $1");
    let change = change.bind(waits[2].message.id.0.to_vec());
    change.execute(&mut connection).await.unwrap();
    refuse(&store, &mut connection, "waiting", "new.tries = 7").await;
    let (logs, _guards) = Logs::collect();
    let release = store.release_now(held, Reason::ServerRestarted);
    let release = timeout(Duration::from_secs(20), release);
    release.await.unwrap().unwrap();
    let logs = logs.lines();
    let leased = "SELECT count(*) FROM waiting WHERE lease IS NOT NULL";
    assert_eq!(number(&mut connection, leased).await, 1);
    let due = "SELECT count(*) FROM waiting WHERE lease IS NULL AND reason = 'server_restarted'";
    assert_eq!(number(&mut connection, due).await, 4);
    let errors: Vec<_> = logs.iter().filter(|line| line.contains("ERROR")).collect();
    let id = waits[2].message.id.to_string();
    assert!(
        matches!(errors[..], [error] if error.contains(&id)),
        "{logs:?}"
    );
    assert!(logs.iter().all(|line| !line.contains("eve")), "{logs:?}");
}

#[tokio::test]
async fn a_wait_whose_message_is_gone_is_deleted() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = messages(2);
    accept(&store, &messages).await;
    store_waits(&store, &messages, now()).await;
    let mut connection = database.connect().await;
    let delete = sqlx::query("DELETE FROM open_messages WHERE id = $1");
    delete
        .bind(messages[0].id.0.to_vec())
        .execute(&mut connection)
        .await
        .unwrap();
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].message.id, messages[1].id);
    let count = "SELECT count(*) FROM waiting";
    assert_eq!(number(&mut connection, count).await, 1);
}

#[tokio::test]
async fn the_sizes_of_the_queues_are_known() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let empty = store.queues().await.unwrap();
    assert_eq!(empty.len(), 9);
    let is_empty = |state: &QueueState| state.size == 0 && state.oldest_due.is_none();
    assert!(empty.iter().all(is_empty));

    accept_as(&store, &[urgent_message([user("ann")])], false).await;
    let messages = messages(3);
    accept(&store, &messages).await;
    store_waits(&store, &messages, 7).await;
    let states = store.queues().await.unwrap();
    let find = |queue, lane| {
        let mut states = states.iter();
        *states
            .find(|it| (it.queue, it.lane) == (queue, lane))
            .unwrap()
    };
    let urgent = find(QueueKind::OpenMessages, Lane::Urgent);
    assert_eq!(urgent.size, 1);
    assert_eq!(
        urgent.oldest_due,
        store.next_due().await.unwrap().urgent_messages
    );
    // These have only waits.
    assert!(is_empty(&find(QueueKind::OpenMessages, Lane::Direct)));
    let waiting = find(QueueKind::Waiting, Lane::Direct);
    assert_eq!((waiting.size, waiting.oldest_due), (3, Some(7)));

    // A newer version can have one more lane.
    let mut connection = database.connect().await;
    let change = "UPDATE open_messages SET lane = 9 WHERE lane = 0";
    connection.execute(change).await.unwrap();
    let states = store.queues().await.unwrap();
    let sizes = states.iter().map(|state| state.size);
    assert_eq!((states.len(), sizes.sum::<u64>()), (9, 3));
}
