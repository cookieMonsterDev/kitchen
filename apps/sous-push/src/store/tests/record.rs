use std::{sync::Arc, time::Duration};

use kitchen_telemetry::testing::{Collector, Logs};
use sqlx::{AnyConnection, Row};
use tokio::time::timeout;

use super::{accept, number, refuse, settle, store_waits, text};
use crate::{
    message::{Ended, Message},
    model::{Lane, ProviderKind, Status, millis, now},
    reason::Reason,
    store::{
        Finished, Held, NewWait, Partial, Recorded, Results, Store, StoreError, StoreOptions,
        nodes::GRACE, testing::TestDatabase, writer::testing::LostAnswer,
    },
    story::{Entry, Story},
    telemetry::Telemetry,
    testing::{ended, message, user, user_device},
    webhooks::{DelayedEvent, Event, EventBuilder},
};

const OPEN: &str = "SELECT count(*) FROM open_messages";
const WAITING: &str = "SELECT count(*) FROM waiting";
const HISTORY: &str = "SELECT count(*) FROM messages";
const DELIVERIES: &str = "SELECT count(*) FROM deliveries";
const EVENTS: &str = "SELECT count(*) FROM event_batches";

fn some_message() -> Arc<Message> {
    Arc::new(message([
        user_device("ann", "phone"),
        user_device("bob", "phone"),
    ]))
}

fn accepted(user: &str) -> Ended {
    ended(user, "phone", Status::Accepted, None)
}

fn failed(user: &str) -> Ended {
    ended(user, "phone", Status::Failed, Some(Reason::AddressInvalid))
}

fn finished(message: &Arc<Message>, deliveries: Vec<Ended>) -> Finished {
    Finished {
        message: Arc::clone(message),
        finished_at: 7,
        deliveries,
    }
}

fn partial(message: &Arc<Message>, deliveries: Vec<Ended>, gives_up_lease: bool) -> Partial {
    Partial {
        message: Arc::clone(message),
        deliveries,
        were_waiting: false,
        gives_up_lease,
    }
}

async fn counts(connection: &mut AnyConnection) -> [i64; 4] {
    let mut counts = [0; 4];
    for (count, query) in counts.iter_mut().zip([OPEN, WAITING, HISTORY, DELIVERIES]) {
        *count = number(connection, query).await;
    }
    counts
}

/// Status, reason, recipients, accepted, failed and stopped of the only finished message.
async fn history(connection: &mut AnyConnection) -> (i64, Option<String>, [i64; 4]) {
    let query = "SELECT status, reason, recipients, accepted, failed, stopped FROM messages";
    let row = sqlx::query(query).fetch_one(connection).await.unwrap();
    let counts = [2, 3, 4, 5].map(|column| row.get(column));
    (row.get(0), row.get(1), counts)
}

async fn record(store: &Store, results: Results) -> Recorded {
    let recorded = store.record_now(results).await.unwrap();
    assert_eq!(recorded.lost, []);
    recorded
}

#[tokio::test]
async fn a_finished_message_leaves_its_history_and_no_content() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let message = some_message();
    accept(&store, &[Arc::clone(&message)]).await;
    let mut sent = failed("bob");
    sent.provider_id = Some("id \"1\"".into());
    sent.story.push(Entry::waiting(5, Reason::SpeedLimit, None));
    let results = Results {
        finished: vec![finished(&message, vec![accepted("ann"), sent])],
        keeps_events: true,
        ..Results::default()
    };
    // The app of the tests does not ask for the event of accepted messages.
    assert_eq!(record(&store, results).await.events, []);
    let mut connection = database.connect().await;
    assert_eq!(counts(&mut connection).await, [0, 0, 1, 2]);
    assert_eq!(history(&mut connection).await, (1, None, [2, 1, 1, 0]));
    let row = sqlx::query(
        "SELECT provider, status, reason, tries, took, provider_id, story FROM deliveries \
         WHERE user_id = 'bob'",
    );
    let row = row.fetch_one(&mut connection).await.unwrap();
    let numbers = [0, 1, 3, 4].map(|column| row.get::<i64, _>(column));
    assert_eq!(numbers, [1, 2, 1, 50]);
    assert_eq!(row.get::<&str, _>(2), "address_invalid");
    assert_eq!(row.get::<&str, _>(5), "id \"1\"");
    let story = Story::read(row.get(6)).unwrap();
    assert_eq!(story.entries()[0].at, 5);
    let empty = "SELECT story FROM deliveries WHERE user_id = 'ann'";
    assert_eq!(text(&mut connection, empty).await, None);
    let empty = "SELECT story FROM messages";
    assert_eq!(text(&mut connection, empty).await, None);
}

#[tokio::test]
async fn events_are_stored_with_what_they_tell() {
    for keeps_events in [true, false] {
        let database = TestDatabase::new();
        let store = database.open().await;
        let messages = [some_message(), some_message()];
        accept(&store, &messages).await;
        let results = Results {
            finished: messages
                .iter()
                .map(|message| finished(message, vec![failed("ann"), failed("bob")]))
                .collect(),
            keeps_events,
            ..Results::default()
        };
        let recorded = record(&store, results).await;
        let mut connection = database.connect().await;
        let query = "SELECT event_count, tries, lease, body FROM event_batches";
        let row = sqlx::query(query).fetch_one(&mut connection).await.unwrap();
        let lease = keeps_events.then(|| store.lease().node());
        assert_eq!(row.get::<i64, _>(0), 2);
        assert_eq!(row.get::<i64, _>(1), i64::from(keeps_events));
        assert_eq!(row.get::<Option<i64>, _>(2), lease);
        if keeps_events {
            let [batch] = &*recorded.events else {
                panic!("{:?}", recorded.events);
            };
            assert_eq!(row.get::<&str, _>(3).as_bytes(), &*batch.body);
        } else {
            assert_eq!(recorded.events, []);
        }
    }
}

/// One delivery ends at once, and another one waits twice.
#[tokio::test]
async fn a_message_finishes_with_its_last_wait() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    let message = some_message();
    accept(&store, &[Arc::clone(&message)]).await;
    store_waits(&store, &[Arc::clone(&message)], now()).await;
    let results = Results {
        partial: vec![partial(&message, vec![failed("bob")], true)],
        ..Results::default()
    };
    // `store_waits` gave up the lease, so this comes too late.
    let recorded = store.record_now(results).await.unwrap();
    assert_eq!(recorded.lost, [message.id]);
    assert_eq!(counts(&mut connection).await, [1, 1, 0, 0]);

    let message = some_message();
    accept(&store, &[Arc::clone(&message)]).await;
    let results = Results {
        partial: vec![partial(&message, vec![failed("bob")], true)],
        waits: vec![super::new_wait(&message, "ann", "phone", now())],
        ..Results::default()
    };
    record(&store, results).await;
    assert_eq!(counts(&mut connection).await, [2, 2, 0, 1]);

    let mut waits = other.take_waiting_now(Lane::Direct, 10).await.unwrap();
    waits.retain(|wait| wait.message.id == message.id);
    let wait = waits.pop().unwrap();
    let mut story = wait.story;
    story.push(Entry::waiting(now(), Reason::DeviceThrottled, None));
    let results = Results {
        waits: vec![NewWait {
            message: wait.message,
            user: wait.user,
            device: wait.device,
            provider: Some(ProviderKind::Fcm),
            due_at: now(),
            reason: Reason::DeviceThrottled,
            tries: 2,
            story,
            was_waiting: true,
        }],
        ..Results::default()
    };
    record(&other, results).await;
    assert_eq!(counts(&mut connection).await, [2, 2, 0, 1]);

    let wait = store
        .take_waiting_now(Lane::Direct, 10)
        .await
        .unwrap()
        .pop();
    let wait = wait.unwrap();
    assert_eq!((wait.tries, wait.story.entries().len()), (2, 2));
    let results = Results {
        partial: vec![Partial {
            message: wait.message,
            deliveries: vec![failed("ann")],
            were_waiting: true,
            gives_up_lease: false,
        }],
        keeps_events: true,
        ..Results::default()
    };
    let recorded = record(&store, results).await;
    assert_eq!(counts(&mut connection).await, [1, 1, 1, 2]);
    let reason = Some("address_invalid".to_owned());
    assert_eq!(history(&mut connection).await, (2, reason, [2, 0, 2, 0]));
    // The event names the delivery that this node knows of, and counts the other one.
    let body: serde_json::Value = serde_json::from_slice(&recorded.events[0].body).unwrap();
    let data = &body["data"]["events"][0]["data"];
    assert_eq!(data["failed"], 2, "{data}");
    assert_eq!(data["problems"].as_array().unwrap().len(), 1, "{data}");
}

/// The last deliveries of messages end on two nodes at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_nodes_finish_a_message_once() {
    const COUNT: usize = 200;
    let database = TestDatabase::new();
    let stores = [database.open().await, database.open().await];
    let messages: Vec<_> = (0..COUNT).map(|_| some_message()).collect();
    accept(&stores[0], &messages).await;
    let at = now();
    let results = Results {
        waits: messages
            .iter()
            .flat_map(|message| {
                ["ann", "bob"].map(|user| super::new_wait(message, user, "phone", at))
            })
            .collect(),
        partial: messages
            .iter()
            .map(|message| partial(message, Vec::new(), true))
            .collect(),
        ..Results::default()
    };
    record(&stores[0], results).await;
    let nodes = stores.iter().cloned().map(|store| {
        tokio::spawn(async move {
            loop {
                let waits = store.take_waiting_now(Lane::Direct, 20).await.unwrap();
                if waits.is_empty() {
                    return;
                }
                let partial = waits.into_iter().map(|wait| Partial {
                    deliveries: vec![failed(&wait.user)],
                    message: wait.message,
                    were_waiting: true,
                    gives_up_lease: false,
                });
                let results = Results {
                    partial: partial.collect(),
                    ..Results::default()
                };
                record(&store, results).await;
            }
        })
    });
    for node in nodes.collect::<Vec<_>>() {
        node.await.unwrap();
    }
    let mut connection = database.connect().await;
    let count = COUNT as i64;
    assert_eq!(counts(&mut connection).await, [0, 0, count, 2 * count]);
    let events = "SELECT CAST(sum(event_count) AS BIGINT) FROM event_batches";
    assert_eq!(number(&mut connection, events).await, count);
}

/// The message ends when the node gives up its lease, not with the last wait before that.
#[tokio::test]
async fn a_message_that_a_node_still_sends_is_not_finished() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let message = some_message();
    accept(&store, &[Arc::clone(&message)]).await;
    let results = Results {
        waits: vec![super::new_wait(&message, "ann", "phone", now())],
        ..Results::default()
    };
    record(&store, results).await;
    let wait = store
        .take_waiting_now(Lane::Direct, 10)
        .await
        .unwrap()
        .pop();
    let results = Results {
        partial: vec![Partial {
            message: wait.unwrap().message,
            deliveries: vec![accepted("ann")],
            were_waiting: true,
            gives_up_lease: true,
        }],
        ..Results::default()
    };
    record(&store, results).await;
    assert_eq!(counts(&mut connection).await, [1, 0, 0, 1]);
    let results = Results {
        partial: vec![partial(&message, vec![accepted("bob")], true)],
        ..Results::default()
    };
    record(&store, results).await;
    assert_eq!(counts(&mut connection).await, [0, 0, 1, 2]);
    assert_eq!(history(&mut connection).await, (1, None, [2, 2, 0, 0]));
}

/// A node released the rest of a message after a part of it had ended.
#[tokio::test]
async fn a_released_message_finishes_after_it_was_taken_again() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let message = some_message();
    accept(&store, &[Arc::clone(&message)]).await;
    let results = Results {
        partial: vec![partial(
            &message,
            vec![accepted("ann"), accepted("bob")],
            false,
        )],
        ..Results::default()
    };
    record(&store, results).await;
    let held = Held {
        messages: vec![message.id],
        waits: Vec::new(),
    };
    store
        .release_now(held, Reason::ServerRestarted)
        .await
        .unwrap();
    assert_eq!(counts(&mut connection).await, [1, 0, 0, 2]);
    let taken = store
        .take_messages_now(Lane::Direct, 10)
        .await
        .unwrap()
        .pop();
    let taken = Arc::new(taken.unwrap());
    let before = store.handled_before(&[taken.id]).await.unwrap();
    let expected = ["ann", "bob"].map(|user| (message.id, user.into(), "phone".into()));
    assert_eq!(before, expected.into());
    let results = Results {
        partial: vec![partial(&taken, Vec::new(), true)],
        ..Results::default()
    };
    record(&store, results).await;
    assert_eq!(counts(&mut connection).await, [0, 0, 1, 2]);
}

/// A user without a known device waits as a whole, and has two devices after that.
#[tokio::test]
async fn the_wait_of_a_whole_user_ends_with_its_deliveries() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let message = Arc::new(message([user("ann")]));
    accept(&store, &[Arc::clone(&message)]).await;
    let results = Results {
        waits: vec![super::new_wait(&message, "ann", "", now())],
        partial: vec![partial(&message, Vec::new(), true)],
        ..Results::default()
    };
    record(&store, results).await;
    let wait = store
        .take_waiting_now(Lane::Direct, 10)
        .await
        .unwrap()
        .pop();
    let wait = wait.unwrap();
    assert_eq!(wait.message.recipients, [user("ann")]);
    let results = Results {
        partial: vec![Partial {
            message: Arc::clone(&wait.message),
            deliveries: vec![accepted("ann")],
            were_waiting: true,
            gives_up_lease: false,
        }],
        waits: vec![NewWait {
            was_waiting: true,
            ..super::new_wait(&wait.message, "ann", "tablet", now())
        }],
        ..Results::default()
    };
    record(&store, results).await;
    assert_eq!(counts(&mut connection).await, [1, 1, 0, 1]);
    let waiting = "SELECT device_id FROM waiting";
    assert_eq!(text(&mut connection, waiting).await.unwrap(), "tablet");
}

#[tokio::test]
async fn results_without_the_lease_are_not_stored() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    let messages: Vec<_> = (0..4).map(|_| some_message()).collect();
    accept(&store, &messages).await;
    // Another node took over two of them.
    for (message, other_lease) in messages[..2].iter().zip([None, Some(other.lease().node())]) {
        let update = sqlx::query("UPDATE open_messages SET lease = $1 WHERE id = $2");
        let update = update.bind(other_lease).bind(message.id.0.to_vec());
        update.execute(&mut connection).await.unwrap();
    }
    let all = |message| finished(message, vec![failed("ann"), failed("bob")]);
    let results = Results {
        finished: vec![all(&messages[0]), all(&messages[2])],
        partial: vec![
            partial(&messages[1], vec![failed("ann")], false),
            partial(&messages[3], vec![failed("ann")], false),
        ],
        waits: vec![
            super::new_wait(&messages[1], "bob", "phone", now()),
            super::new_wait(&messages[3], "bob", "phone", now()),
        ],
        keeps_events: true,
        ..Results::default()
    };
    let mut recorded = store.record_now(results).await.unwrap();
    recorded.lost.sort_unstable();
    let mut lost = [messages[0].id, messages[1].id];
    lost.sort_unstable();
    assert_eq!(recorded.lost, lost);
    assert_eq!(recorded.events[0].count, 1);
    assert_eq!(counts(&mut connection).await, [3, 1, 1, 3]);
}

/// All that the node had is lost, even when nobody has it yet.
#[tokio::test]
async fn results_of_an_old_number_are_lost() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = [some_message()];
    accept(&store, &messages).await;
    let node = store.lease().node();
    store.lease().lose();
    let results = Results {
        finished: vec![finished(&messages[0], vec![accepted("ann")])],
        ..Results::default()
    };
    let recorded = store.record(node, Arc::new(results)).await.unwrap();
    assert_eq!(recorded.lost, [messages[0].id]);
    let mut connection = database.connect().await;
    assert_eq!(counts(&mut connection).await, [1, 0, 0, 0]);
}

/// The caller cannot repeat them, so the store finds out what became of the transaction.
#[tokio::test]
async fn results_without_an_answer_are_stored_once() {
    for answer in LostAnswer::ALL {
        for has_events in [true, false] {
            let database = TestDatabase::new();
            let store = database.open().await;
            let mut connection = database.connect().await;
            let end = if has_events { failed } else { accepted };
            let messages = [some_message(), some_message()];
            accept(&store, &messages).await;
            store.writer.lose_answer(0, answer);
            let results = Results {
                finished: vec![finished(&messages[0], vec![end("ann"), end("bob")])],
                partial: vec![partial(&messages[1], vec![end("ann")], true)],
                waits: vec![super::new_wait(&messages[1], "bob", "phone", now())],
                keeps_events: true,
                ..Results::default()
            };
            let recorded = record(&store, results).await;
            assert_eq!(counts(&mut connection).await, [1, 1, 1, 3]);
            assert_eq!(recorded.events.len(), usize::from(has_events));
            assert_eq!(number(&mut connection, EVENTS).await, i64::from(has_events));
            if has_events {
                // The sender gets the batch that is in the table.
                let query = "SELECT body FROM event_batches";
                let body = text(&mut connection, query).await.unwrap();
                assert_eq!(body.as_bytes(), &*recorded.events[0].body);
            }

            // The same for a delivery that only waits again.
            let wait = store
                .take_waiting_now(Lane::Direct, 10)
                .await
                .unwrap()
                .pop();
            let wait = wait.unwrap();
            store.writer.lose_answer(0, answer);
            let again = NewWait {
                was_waiting: true,
                ..super::new_wait(&wait.message, "bob", "phone", now() + 1)
            };
            let results = Results {
                waits: vec![again],
                ..Results::default()
            };
            record(&store, results).await;
            assert_eq!(counts(&mut connection).await, [1, 1, 1, 3]);
            let leased = "SELECT count(*) FROM waiting WHERE lease IS NOT NULL";
            assert_eq!(number(&mut connection, leased).await, 0);
        }
    }
}

/// Events of the dispatcher that no result comes with, such as a part after a refusal.
#[tokio::test]
async fn events_alone_without_an_answer_are_stored_once() {
    for answer in LostAnswer::ALL {
        let database = TestDatabase::new();
        let store = database.open().await;
        let event = store.events.message_delayed(&DelayedEvent {
            id: some_message().id,
            app: "shop",
            lane: Lane::Direct,
            user: "ann",
            device: "phone",
            reason: Reason::ProviderBusy,
            until: now(),
            at: now(),
        });
        let results = Results {
            events: event.into_iter().collect(),
            ..Results::default()
        };
        assert_eq!(results.events.len(), 1);
        store.writer.lose_answer(0, answer);
        record(&store, results).await;
        let mut connection = database.connect().await;
        assert_eq!(number(&mut connection, EVENTS).await, 1, "{answer:?}");
    }
}

/// The commit is done, but its answer is lost. Until the store asks again, this node took the wait, and
/// another one delivered the event.
#[tokio::test]
async fn a_wait_that_was_taken_again_is_not_stored_again() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let message = Arc::new(message([user_device("ann", "phone")]));
    accept(&store, &[Arc::clone(&message)]).await;
    store_waits(&store, &[Arc::clone(&message)], now()).await;
    let wait = store
        .take_waiting_now(Lane::Direct, 10)
        .await
        .unwrap()
        .pop();
    let at = now();
    let again = NewWait {
        tries: 2,
        was_waiting: true,
        ..super::new_wait(&wait.unwrap().message, "ann", "phone", at)
    };
    let delayed = DelayedEvent {
        id: message.id,
        app: &message.app,
        lane: message.lane,
        user: "ann",
        device: "phone",
        reason: Reason::DeviceThrottled,
        until: at,
        at,
    };
    let results = Results {
        waits: vec![again],
        events: Vec::from_iter(store.events.message_delayed(&delayed)),
        ..Results::default()
    };
    assert_eq!(results.events.len(), 1);
    store.writer.lose_answer(0, LostAnswer::Stored);
    let take = async {
        let stored = "SELECT count(*) FROM waiting WHERE tries = 2";
        while number(&mut connection, stored).await == 0 {
            settle().await;
        }
        loop {
            if let Some(wait) = store
                .take_waiting_now(Lane::Direct, 10)
                .await
                .unwrap()
                .pop()
            {
                let delete = sqlx::query("DELETE FROM event_batches");
                delete.execute(&mut connection).await.unwrap();
                return wait;
            }
        }
    };
    let (recorded, wait) = tokio::join!(store.record_now(results), take);
    assert_eq!(recorded.unwrap().lost, []);
    assert_eq!(wait.tries, 2);
    // It is still with this node.
    let waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    assert_eq!(waits.len(), 0);
    assert_eq!(number(&mut connection, EVENTS).await, 0);
}

/// Without that, one wrong value would keep the results of all others from being stored.
#[tokio::test]
async fn a_result_that_the_database_refuses_does_not_hold_the_others_back() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    refuse(&store, &mut connection, "deliveries", "new.user_id = 'eve'").await;
    let messages: Vec<_> = (0..20).map(|_| some_message()).collect();
    accept(&store, &messages).await;
    let all = messages.iter().enumerate().map(|(position, message)| {
        let user = if position == 9 { "eve" } else { "bob" };
        finished(message, vec![failed("ann"), failed(user)])
    });
    let results = Results {
        finished: all.collect(),
        keeps_events: true,
        ..Results::default()
    };
    let (logs, _guards) = Logs::collect();
    let recording = timeout(Duration::from_secs(20), store.record_now(results));
    let recorded = recording
        .await
        .expect("it does not repeat what cannot work")
        .unwrap();
    assert_eq!(recorded.lost, [messages[9].id]);
    assert_eq!(counts(&mut connection).await, [1, 0, 19, 38]);
    let events = recorded.events.iter().map(|batch| batch.count);
    assert_eq!(events.sum::<u32>(), 19);
    let logs = logs.lines();
    let errors: Vec<_> = logs.iter().filter(|line| line.contains("ERROR")).collect();
    let id = messages[9].id.to_string();
    assert!(
        matches!(errors[..], [error] if error.contains(&id)),
        "{logs:?}"
    );
    assert!(logs.iter().all(|line| !line.contains("eve")), "{logs:?}");
}

/// The recorder waits for its results, so a panic would stop all that the node sends.
#[tokio::test]
async fn a_result_that_makes_the_store_panic_does_not_hold_the_others_back() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages: Vec<_> = (0..20).map(|_| some_message()).collect();
    accept(&store, &messages).await;
    let all = messages.iter();
    let all = all.map(|message| finished(message, vec![accepted("ann"), accepted("bob")]));
    let not_json = Event {
        webhook: "backend".into(),
        lane: Lane::Direct,
        json: "{".into(),
    };
    let results = Results {
        finished: all.collect(),
        events: vec![not_json],
        ..Results::default()
    };
    let recording = timeout(Duration::from_secs(20), store.record_now(results));
    let recorded = recording
        .await
        .expect("it does not repeat what cannot work");
    assert_eq!(recorded.unwrap().lost, []);
    assert_eq!(counts(&mut connection).await, [0, 0, 20, 40]);
}

/// The recorder made a mistake, or a node before had stored one of them.
#[tokio::test]
async fn a_delivery_that_ended_before_does_not_hold_the_others_back() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = [some_message(), some_message()];
    accept(&store, &messages).await;
    let first = || partial(&messages[0], vec![accepted("ann")], false);
    let results = Results {
        partial: vec![first()],
        ..Results::default()
    };
    record(&store, results).await;
    let results = Results {
        partial: vec![first(), partial(&messages[0], vec![failed("bob")], true)],
        finished: vec![finished(
            &messages[1],
            vec![accepted("ann"), accepted("bob")],
        )],
        ..Results::default()
    };
    record(&store, results).await;
    assert_eq!(counts(&mut connection).await, [0, 0, 2, 4]);
    let query = "SELECT count(*) FROM messages WHERE accepted = 1 AND failed = 1";
    assert_eq!(number(&mut connection, query).await, 1);
}

#[tokio::test]
async fn results_wait_until_the_database_can_store_them() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = [some_message()];
    accept(&store, &messages).await;
    // Something else holds the lock that the results need.
    let mut other = database.connect().await;
    let begin = store.engine.begin_write();
    sqlx::query(begin).execute(&mut other).await.unwrap();
    let lock = "UPDATE open_messages SET story = NULL";
    sqlx::query(lock).execute(&mut other).await.unwrap();
    let results = Results {
        finished: vec![finished(&messages[0], vec![accepted("ann")])],
        ..Results::default()
    };
    let record = tokio::spawn({
        let store = store.clone();
        async move { store.record_now(results).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!record.is_finished());
    sqlx::query("COMMIT").execute(&mut other).await.unwrap();
    assert_eq!(record.await.unwrap().unwrap().lost, []);
    store.close().await;
    let results = Results {
        finished: vec![finished(&messages[0], vec![accepted("ann")])],
        ..Results::default()
    };
    let closed = store.record_now(results).await;
    assert!(matches!(closed, Err(StoreError::Database(_))), "{closed:?}");
}

/// The takeover releases the message while the results are on their way.
#[tokio::test]
async fn a_message_is_recorded_or_released_but_not_both() {
    let database = TestDatabase::new();
    let (store, other) = (database.open().await, database.open().await);
    let mut connection = database.connect().await;
    let messages: Vec<_> = (0..50).map(|_| some_message()).collect();
    accept(&store, &messages).await;
    let update = sqlx::query("UPDATE nodes SET lease_until = $1 WHERE id = $2")
        .bind(now() - millis(GRACE) - 1)
        .bind(store.lease().node());
    update.execute(&mut connection).await.unwrap();
    let records = messages.iter().map(|message| {
        let deliveries = vec![accepted("ann"), accepted("bob")];
        store.record_now(Results {
            finished: vec![finished(message, deliveries)],
            ..Results::default()
        })
    });
    let records = futures_util::future::join_all(records);
    let (records, released) = tokio::join!(records, other.take_over());
    let lost = records
        .into_iter()
        .flat_map(|recorded| recorded.unwrap().lost);
    let lost = lost.count() as u64;
    assert_eq!(released.unwrap(), lost);
    let stored = 50 - lost as i64;
    assert_eq!(
        counts(&mut connection).await,
        [lost as i64, 0, stored, 2 * stored]
    );
}

#[tokio::test]
async fn the_commits_that_a_message_waits_for_are_spans() {
    let collector = Collector::start().await;
    let telemetry = Telemetry::exported_to(&collector);
    let database = TestDatabase::new();
    let options = StoreOptions {
        lease_duration: Duration::from_secs(30),
        events: EventBuilder::default(),
        metrics: telemetry.metrics(),
    };
    let store = database.open_with(options).await.unwrap();
    let message = some_message();
    accept(&store, &[Arc::clone(&message)]).await;
    let results = Results {
        finished: vec![finished(&message, vec![accepted("ann"), failed("bob")])],
        ..Results::default()
    };
    record(&store, results).await;
    telemetry.shutdown().await;
    let spans = collector.spans();
    assert_eq!(spans.keys().collect::<Vec<_>>(), ["accept", "record"]);
    assert_eq!(spans["accept"][0].attributes[0].key, "rows");
}
