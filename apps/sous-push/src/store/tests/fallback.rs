//! The event `message.fallback`: once for each user, and not after somebody opened the message.

use std::sync::Arc;

use serde_json::Value;
use sqlx::{AnyConnection, Row};

use super::{accept, accept_as, new_wait, number};
use crate::{
    config::{App, Config, FallbackConfig},
    message::{Ended, Message, Options, Recipient},
    model::{Lane, Millis, Status, now},
    reason::Reason,
    store::{
        Cancelled, Finished, NewWait, Partial, Results, Store, StoreOptions, TrackingReport,
        testing::TestDatabase, writer::testing::LostAnswer,
    },
    telemetry::Metrics,
    testing::{APP, ended, message, user},
    tracking::{Target, TrackingEventKind, device_hash},
    webhooks::EventBuilder,
};

const AFTER: Millis = 300_000;
const DELETE_ALL: &str = "DELETE FROM event_batches";

/// A node of an app with this feature, or without it.
async fn open(database: &TestDatabase, is_on: bool) -> Store {
    let mut config = Config::for_tests("/unused".as_ref());
    let mut shop = App::for_tests(APP);
    shop.fallback = is_on.then_some(FallbackConfig {});
    config.apps.insert(APP.into(), shop.into());
    let options = StoreOptions {
        lease_duration: std::time::Duration::from_secs(30),
        events: EventBuilder::new(&config.apps, &config.webhooks),
        metrics: Metrics::default(),
    };
    database.open_with(options).await.unwrap()
}

fn with_fallback(recipients: impl IntoIterator<Item = Recipient>) -> Arc<Message> {
    Arc::new(Message {
        options: Some(Box::new(Options {
            fallback_after: Some((AFTER / 1000) as u32),
            ..Options::default()
        })),
        ..message(recipients)
    })
}

fn accepted(user: &str, device: &str) -> Ended {
    ended(user, device, Status::Accepted, None)
}

fn failed(user: &str, device: &str) -> Ended {
    ended(user, device, Status::Failed, Some(Reason::AddressInvalid))
}

fn finished(message: &Arc<Message>, deliveries: Vec<Ended>) -> Results {
    Results {
        finished: vec![Finished {
            message: Arc::clone(message),
            finished_at: now(),
            deliveries,
        }],
        ..Results::default()
    }
}

fn partial(message: &Arc<Message>, deliveries: Vec<Ended>, waits: Vec<NewWait>) -> Results {
    Results {
        partial: vec![Partial {
            message: Arc::clone(message),
            deliveries,
            were_waiting: false,
            gives_up_lease: true,
        }],
        waits,
        ..Results::default()
    }
}

async fn record(store: &Store, results: Results) {
    assert_eq!(store.record_now(results).await.unwrap().lost, []);
}

/// Ends the only delivery that waits.
async fn end_wait(store: &Store, end: Ended) {
    let mut waits = store.take_waiting_now(Lane::Direct, 10).await.unwrap();
    let wait = waits.pop().unwrap();
    let results = Results {
        partial: vec![Partial {
            message: wait.message,
            deliveries: vec![end],
            were_waiting: true,
            gives_up_lease: false,
        }],
        ..Results::default()
    };
    record(store, results).await;
}

/// User, reason and time of the events, by user.
async fn fallbacks(connection: &mut AnyConnection) -> Vec<(String, String, Millis)> {
    let rows = sqlx::query("SELECT body, due_at FROM event_batches");
    let rows = rows.fetch_all(connection).await.unwrap();
    let mut fallbacks = Vec::new();
    for row in &rows {
        let body: Value = serde_json::from_str(row.get(0)).unwrap();
        for event in body["data"]["events"].as_array().unwrap() {
            if event["type"] == "message.fallback" {
                let text = |name: &str| event["data"][name].as_str().unwrap().to_owned();
                fallbacks.push((text("user"), text("reason"), row.get(1)));
            }
        }
    }
    fallbacks.sort_unstable();
    fallbacks
}

async fn opened(store: &Store, message: &Message, user: &str, device: &str) {
    let report = TrackingReport {
        app: APP.into(),
        target: Target::Message {
            id: message.id,
            device_hash: device_hash(user, device),
        },
        kind: TrackingEventKind::Opened,
        at: now(),
    };
    store.record_tracking(vec![report]).await.unwrap();
}

#[tokio::test]
async fn each_user_has_time_to_open_what_arrived_and_the_others_have_none() {
    let database = TestDatabase::new();
    let store = open(&database, true).await;
    let mut connection = database.connect().await;
    let message = with_fallback(["ann", "bob", "cat", "dan"].map(user));
    accept(&store, &[Arc::clone(&message)]).await;
    let deliveries = vec![
        accepted("ann", "phone"),
        failed("ann", "old"),
        failed("bob", "phone"),
        ended("cat", "", Status::Failed, Some(Reason::NoDevice)),
        ended("dan", "", Status::Skipped, Some(Reason::UserOnline)),
    ];
    let before = now();
    record(&store, finished(&message, deliveries)).await;
    let events = fallbacks(&mut connection).await;
    let expected = [
        ("ann", "not_opened"),
        ("bob", "address_invalid"),
        ("cat", "no_device"),
    ];
    let names = events.iter().map(|(user, reason, _)| (&**user, &**reason));
    assert!(names.eq(expected), "{events:?}");
    let due: Vec<_> = events.iter().map(|(_, _, due_at)| *due_at).collect();
    assert!(due[0] >= before + AFTER && due[0] <= now() + AFTER);
    assert!(due[1..].iter().all(|due_at| *due_at <= now()));

    // Without an app that wants it, nothing is stored.
    let database = TestDatabase::new();
    let store = open(&database, false).await;
    accept(&store, &[Arc::clone(&message)]).await;
    let deliveries = vec![failed("bob", "phone")];
    record(&store, finished(&message, deliveries)).await;
    assert_eq!(fallbacks(&mut database.connect().await).await, []);
}

#[tokio::test]
async fn opening_on_one_device_is_enough_whatever_comes_later() {
    let database = TestDatabase::new();
    let store = open(&database, true).await;
    let mut connection = database.connect().await;
    let message = with_fallback([user("ann"), user("bob")]);
    accept(&store, &[Arc::clone(&message)]).await;
    let first = vec![accepted("ann", "phone"), accepted("bob", "phone")];
    let waits = vec![new_wait(&message, "ann", "tablet", now())];
    record(&store, partial(&message, first, waits)).await;
    assert_eq!(fallbacks(&mut connection).await.len(), 2);

    opened(&store, &message, "ann", "phone").await;
    let left = fallbacks(&mut connection).await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].0, "bob");
    // The tablet does not start the time again.
    end_wait(&store, accepted("ann", "tablet")).await;
    assert_eq!(fallbacks(&mut connection).await, left);
}

#[tokio::test]
async fn an_event_that_was_sent_never_comes_again() {
    let database = TestDatabase::new();
    let store = open(&database, true).await;
    let mut connection = database.connect().await;
    let message = with_fallback([user("ann")]);
    accept(&store, &[Arc::clone(&message)]).await;
    let waits = vec![new_wait(&message, "ann", "phone", now())];
    record(&store, partial(&message, Vec::new(), waits)).await;
    let events = fallbacks(&mut connection).await;
    assert_eq!(events[0].1, "not_opened");

    // The provider was away for longer than the time to open the message.
    sqlx::query(DELETE_ALL)
        .execute(&mut connection)
        .await
        .unwrap();
    end_wait(&store, failed("ann", "phone")).await;
    assert_eq!(
        number(&mut connection, "SELECT count(*) FROM messages").await,
        1
    );
    assert_eq!(fallbacks(&mut connection).await, []);
}

#[tokio::test]
async fn is_due_at_once_when_the_last_delivery_ends_without_success() {
    let database = TestDatabase::new();
    let store = open(&database, true).await;
    let mut connection = database.connect().await;
    let message = with_fallback([user("ann")]);
    accept(&store, &[Arc::clone(&message)]).await;
    let waits = vec![new_wait(&message, "ann", "tablet", now())];
    record(
        &store,
        partial(&message, vec![failed("ann", "phone")], waits),
    )
    .await;
    let waiting = fallbacks(&mut connection).await;
    assert_eq!(waiting[0].1, "not_opened");
    assert!(waiting[0].2 > now());

    // Another node, as after a restart.
    let other = open(&database, true).await;
    end_wait(&other, failed("ann", "tablet")).await;
    let due = fallbacks(&mut connection).await;
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1, "address_invalid");
    assert!(due[0].2 <= now());
}

#[tokio::test]
async fn a_wait_of_a_rule_does_not_begin_the_time() {
    let database = TestDatabase::new();
    let store = open(&database, true).await;
    let mut connection = database.connect().await;
    let message = with_fallback([user("ann")]);
    accept(&store, &[Arc::clone(&message)]).await;
    let wait = NewWait {
        provider: None,
        reason: Reason::QuietHours,
        ..new_wait(&message, "ann", "", now())
    };
    record(&store, partial(&message, Vec::new(), vec![wait])).await;
    assert_eq!(fallbacks(&mut connection).await, []);
    end_wait(&store, accepted("ann", "phone")).await;
    let events = fallbacks(&mut connection).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1, "not_opened");
    assert!(events[0].2 > now());
}

#[tokio::test]
async fn a_cancelled_message_needs_no_other_way() {
    let database = TestDatabase::new();
    let store = open(&database, true).await;
    let mut connection = database.connect().await;
    // The first one waits as a whole, the second one after a failure of one device.
    let whole = with_fallback([user("ann")]);
    accept_as(&store, &[Arc::clone(&whole)], false).await;
    let begun = with_fallback([user("ann")]);
    accept(&store, &[Arc::clone(&begun)]).await;
    let waits = vec![new_wait(&begun, "ann", "tablet", now() + 60_000)];
    record(&store, partial(&begun, vec![failed("ann", "phone")], waits)).await;
    assert_eq!(fallbacks(&mut connection).await.len(), 1);
    for message in [whole, begun] {
        let result = store.cancel(&APP.into(), message.id).await.unwrap();
        assert!(matches!(result, Cancelled::Done { .. }), "{result:?}");
    }
    assert_eq!(fallbacks(&mut connection).await, []);
}

#[tokio::test]
async fn results_without_an_answer_make_one_event() {
    let database = TestDatabase::new();
    let store = open(&database, true).await;
    let mut connection = database.connect().await;
    for answer in LostAnswer::ALL {
        let message = with_fallback([user("ann")]);
        accept(&store, &[Arc::clone(&message)]).await;
        store.writer.lose_answer(0, answer);
        record(&store, finished(&message, vec![accepted("ann", "phone")])).await;
        assert_eq!(fallbacks(&mut connection).await.len(), 1);
        sqlx::query(DELETE_ALL)
            .execute(&mut connection)
            .await
            .unwrap();
    }
}
