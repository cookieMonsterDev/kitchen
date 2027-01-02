//! What a user has read: what waits ends, and the other devices clear the notification.

use std::{collections::BTreeSet, sync::Arc};

use sqlx::AnyConnection;

use super::{accept, accept_as, new_wait, number, text};
use crate::{
    message::{Message, Recipient},
    model::{Lane, MessageId, Millis, ReplaceId, Status, now},
    reason::Reason,
    store::{
        Finished, NewMessage, NewWait, Partial, ReadOutcome, ReadReport, Results, Store,
        WhatWasRead, testing::TestDatabase,
    },
    testing::{APP, ended, message, user, user_device},
};

fn keyed(key: u8, recipients: impl IntoIterator<Item = Recipient>) -> Arc<Message> {
    Arc::new(Message {
        replace_id: Some(ReplaceId([key; 16])),
        ..message(recipients)
    })
}

fn messages(ids: impl IntoIterator<Item = MessageId>) -> WhatWasRead {
    WhatWasRead::Messages(ids.into_iter().collect())
}

fn key(key: u8) -> WhatWasRead {
    WhatWasRead::Replacing {
        id: ReplaceId([key; 16]),
        counter: None,
    }
}

async fn read_at(store: &Store, user: &str, what: WhatWasRead, at: Millis) -> ReadOutcome {
    let report = ReadReport {
        app: APP.into(),
        user: user.into(),
        what,
        at,
        clears: true,
    };
    store.mark_read(&report).await.unwrap()
}

async fn read(store: &Store, user: &str, what: WhatWasRead) -> ReadOutcome {
    read_at(store, user, what, now()).await
}

/// What the next notifications of a user clear.
async fn clears(store: &Store, user: &str) -> Vec<ReplaceId> {
    let row = store.user(&APP.into(), user).await.unwrap();
    let clears = row.map(|row| row.clears).unwrap_or_default();
    clears.into_iter().map(|(id, _)| id).collect()
}

/// A provider accepts the message for the phone of each user.
async fn deliver(store: &Store, message: &Arc<Message>) {
    let deliveries = message.recipients.iter();
    let deliveries =
        deliveries.map(|recipient| ended(&recipient.user, "phone", Status::Accepted, None));
    let results = Results {
        finished: vec![Finished {
            message: Arc::clone(message),
            finished_at: now(),
            deliveries: deliveries.collect(),
        }],
        ..Results::default()
    };
    assert_eq!(store.record_now(results).await.unwrap().lost, []);
}

/// The phone gets it, and the tablet waits.
async fn deliver_partly(store: &Store, message: &Arc<Message>, wait: NewWait) {
    let results = Results {
        partial: vec![Partial {
            message: Arc::clone(message),
            deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
            were_waiting: false,
            gives_up_lease: true,
        }],
        waits: vec![wait],
        ..Results::default()
    };
    assert_eq!(store.record_now(results).await.unwrap().lost, []);
}

async fn count_read(connection: &mut AnyConnection) -> i64 {
    let query = "SELECT count(*) FROM deliveries WHERE read_at IS NOT NULL";
    number(connection, query).await
}

#[tokio::test]
async fn a_message_that_was_read_before_it_was_sent_ends() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let both = Arc::new(message(["ann", "ben"].map(user)));
    let one = Arc::new(message([user_device("ann", "phone"), user("ann")]));
    accept_as(&store, &[Arc::clone(&both), Arc::clone(&one)], false).await;
    let outcome = read(&store, "ann", messages([both.id, one.id])).await;
    let expected = ReadOutcome {
        stopped: 3,
        ..ReadOutcome::default()
    };
    assert_eq!(outcome, expected);
    // Nobody has seen a notification.
    assert_eq!(clears(&store, "ann").await, []);
    let query = "SELECT count(*) FROM deliveries WHERE user_id = 'ann' AND status = 3 \
                 AND reason = 'already_read'";
    assert_eq!(number(&mut connection, query).await, 3);
    let query = "SELECT count(*) FROM messages";
    assert_eq!(number(&mut connection, query).await, 1);

    // The other user still gets it.
    let mut taken = store.take_messages_now(Lane::Direct, 10).await.unwrap();
    let left = taken.pop().unwrap();
    assert_eq!((left.id, taken.len()), (both.id, 0));
    let before = store.handled_before(&[both.id]).await.unwrap();
    assert!(before.contains(&(both.id, "ann".into(), "".into())));
    // A repeat changes nothing, also while a node holds it for the other user.
    let again = read(&store, "ann", messages([both.id, one.id])).await;
    assert_eq!(again, ReadOutcome::default());
}

#[tokio::test]
async fn a_message_that_was_read_after_it_was_sent_disappears_elsewhere() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let sent = Arc::new(message(["ann", "ben"].map(user)));
    accept(&store, &[Arc::clone(&sent)]).await;
    deliver(&store, &sent).await;
    let at = now();
    let outcome = read_at(&store, "ann", messages([sent.id]), at).await;
    let expected = ReadOutcome {
        cleared: 1,
        to_clear: vec![sent.id.into()],
        ..ReadOutcome::default()
    };
    assert_eq!(outcome, expected);
    assert_eq!(count_read(&mut connection).await, 1);
    assert_eq!(clears(&store, "ann").await, [sent.id.into()]);
    assert_eq!(clears(&store, "ben").await, []);
    let query = "SELECT old_at FROM users";
    assert_eq!(number(&mut connection, query).await, at + 86_400_000);

    // Nothing is news in a repeat, so the devices get no other silent update.
    let again = read(&store, "ann", messages([sent.id])).await;
    assert_eq!((again.cleared, again.to_clear), (1, Vec::new()));
    assert_eq!(clears(&store, "ann").await.len(), 1);
}

#[tokio::test]
async fn the_devices_that_still_wait_get_nothing() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let sent = Arc::new(message([user("ann")]));
    accept(&store, &[Arc::clone(&sent)]).await;
    let wait = new_wait(&sent, "ann", "tablet", now() + 60_000);
    deliver_partly(&store, &sent, wait).await;
    let outcome = read(&store, "ann", messages([sent.id])).await;
    assert_eq!((outcome.stopped, outcome.cleared), (1, 1));
    assert_eq!(outcome.held, BTreeSet::new());
    for (query, count) in [
        ("SELECT count(*) FROM waiting", 0),
        ("SELECT count(*) FROM open_messages", 0),
        ("SELECT stopped FROM messages", 1),
    ] {
        assert_eq!(number(&mut connection, query).await, count, "{query}");
    }
}

/// The node that sends it cannot be stopped, so somebody has to look again.
#[tokio::test]
async fn a_message_on_its_way_is_marked_by_a_second_look() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let sent = Arc::new(message([user("ann")]));
    accept(&store, &[Arc::clone(&sent)]).await;
    let at = now();
    let first = read_at(&store, "ann", messages([sent.id]), at).await;
    let held = BTreeSet::from([sent.id]);
    assert_eq!((first.stopped, first.cleared), (0, 1));
    assert_eq!((&first.held, first.to_clear), (&held, Vec::new()));
    assert_eq!(count_read(&mut connection).await, 0);

    deliver(&store, &sent).await;
    let second = read_at(&store, "ann", WhatWasRead::Held(held.clone()), at).await;
    assert_eq!(second.held, BTreeSet::new());
    assert_eq!(second.to_clear, [sent.id.into()]);
    assert_eq!(count_read(&mut connection).await, 1);

    // The user was erased in the meantime, with the message.
    for table in ["messages", "deliveries", "users"] {
        let delete = sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")));
        delete.execute(&mut connection).await.unwrap();
    }
    let third = read_at(&store, "ann", WhatWasRead::Held(held), at).await;
    assert_eq!(third, ReadOutcome::default());
    assert_eq!(
        number(&mut connection, "SELECT count(*) FROM users").await,
        0
    );
}

#[tokio::test]
async fn a_key_is_read_with_all_its_messages_but_the_planned_ones() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let old = keyed(1, [user("ann")]);
    accept(&store, &[Arc::clone(&old)]).await;
    deliver(&store, &old).await;
    let waits = keyed(1, [user("ann")]);
    let others = [keyed(1, [user("ben")]), keyed(2, [user("ann")])];
    accept_as(&store, &[Arc::clone(&waits)], false).await;
    accept_as(&store, &others, false).await;
    let planned = keyed(1, [user("ann")]);
    accept(&store, &[Arc::clone(&planned)]).await;
    let wait = NewWait {
        provider: None,
        reason: Reason::Scheduled,
        ..new_wait(&planned, "ann", "", now() + 60_000)
    };
    let results = Results {
        partial: vec![Partial {
            message: Arc::clone(&planned),
            deliveries: Vec::new(),
            were_waiting: false,
            gives_up_lease: true,
        }],
        waits: vec![wait],
        ..Results::default()
    };
    store.record_now(results).await.unwrap();

    let outcome = read(&store, "ann", key(1)).await;
    assert_eq!((outcome.stopped, outcome.cleared), (1, 1));
    assert_eq!(outcome.to_clear, [ReplaceId([1; 16])]);
    let count = "SELECT count(*) FROM waiting";
    assert_eq!(number(&mut connection, count).await, 1);
    let left = store.take_messages_now(Lane::Direct, 10).await.unwrap();
    let left: BTreeSet<_> = left.iter().map(|message| message.id).collect();
    assert_eq!(left, others.map(|message| message.id).into());

    // The app may show things that never came with a notification.
    let outcome = read(&store, "ann", key(9)).await;
    assert_eq!((outcome.stopped, outcome.cleared), (0, 1));
    assert_eq!(outcome.to_clear, []);
}

#[tokio::test]
async fn an_older_message_does_not_take_a_newer_one_away() {
    let store = TestDatabase::new().open().await;
    let [old, newer] = [(); 2].map(|()| keyed(1, [user("ann")]));
    accept(&store, &[Arc::clone(&old)]).await;
    deliver(&store, &old).await;
    accept(&store, &[Arc::clone(&newer)]).await;
    // One that is planned for later has replaced nothing yet.
    let first = keyed(2, [user("ann")]);
    accept(&store, &[Arc::clone(&first)]).await;
    deliver(&store, &first).await;
    let planned = NewMessage {
        message: keyed(2, [user("ann")]),
        waits_for: Some((now() + 60_000, Reason::Scheduled)),
    };
    store.accept_now(vec![planned], None).await.unwrap();
    let outcome = read(&store, "ann", messages([first.id])).await;
    assert_eq!(outcome.to_clear, [ReplaceId([2; 16])]);

    // The newer one is on its way, and then it is there.
    let outcome = read(&store, "ann", messages([old.id])).await;
    assert_eq!((outcome.cleared, outcome.to_clear), (0, Vec::new()));
    deliver(&store, &newer).await;
    let outcome = read(&store, "ann", messages([old.id])).await;
    assert_eq!(outcome.cleared, 0);
    let outcome = read(&store, "ann", messages([old.id, newer.id])).await;
    assert_eq!(outcome.to_clear[0], ReplaceId([1; 16]));
}

#[tokio::test]
async fn reading_a_group_starts_it_again() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    for name in ["group:chat", "group:news"] {
        let insert = sqlx::query(
            "INSERT INTO user_counters (app, user_id, name, window_start, count) \
             VALUES ('shop', 'ann', $1, 1, 3)",
        );
        insert.bind(name).execute(&mut connection).await.unwrap();
    }
    let group = WhatWasRead::Replacing {
        id: ReplaceId::of_group(&APP.into(), "chat"),
        counter: Some("group:chat".into()),
    };
    read(&store, "ann", group).await;
    let left = text(&mut connection, "SELECT name FROM user_counters").await;
    assert_eq!(left.as_deref(), Some("group:news"));
}

#[tokio::test]
async fn a_user_can_only_report_messages_to_them_and_of_their_app() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let to_ben = Arc::new(message([user("ben")]));
    let of_blog = Arc::new(Message {
        app: "blog".into(),
        ..message([user("ann")])
    });
    let waits = Arc::new(message([user("ben")]));
    accept(&store, &[Arc::clone(&to_ben), Arc::clone(&of_blog)]).await;
    for message in [&to_ben, &of_blog] {
        deliver(&store, message).await;
    }
    accept_as(&store, &[Arc::clone(&waits)], false).await;
    let ids = [to_ben.id, of_blog.id, waits.id];
    let outcome = read(&store, "ann", messages(ids)).await;
    assert_eq!(outcome, ReadOutcome::default());
    let mut connection = database.connect().await;
    assert_eq!(count_read(&mut connection).await, 0);
}

/// Batches of campaigns leave nothing that tells who got them.
#[tokio::test]
async fn an_unknown_message_is_cleared_with_the_next_notification() {
    let store = TestDatabase::new().open().await;
    let id = MessageId::new();
    let outcome = read(&store, "ann", messages([id])).await;
    assert_eq!((outcome.cleared, outcome.to_clear), (1, Vec::new()));
    assert_eq!(clears(&store, "ann").await, [id.into()]);
}

#[tokio::test]
async fn keeps_twenty_and_forgets_what_is_shown_again() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let ids: Vec<_> = (0..25).map(|_| MessageId::new()).collect();
    let at = now();
    let outcome = read_at(&store, "ann", messages(ids[..24].to_vec()), at).await;
    assert_eq!(outcome.cleared, 20);
    read_at(&store, "ann", messages([ids[24]]), at + 1).await;
    let left = clears(&store, "ann").await;
    assert_eq!((left.len(), left[0]), (20, ids[24].into()));

    let shown = (APP.into(), "ann".into(), left[0], at + 1);
    let read_since = (APP.into(), "ann".into(), left[1], at - 1);
    let nobody = (APP.into(), "zoe".into(), left[2], at);
    let shown = BTreeSet::from([shown, read_since, nobody]);
    store.forget_clears(&shown).await.unwrap();
    assert_eq!(clears(&store, "ann").await, left[1..]);
}

#[tokio::test]
async fn without_the_feature_what_waits_still_ends() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let waits = Arc::new(message([user("ann")]));
    let sent = Arc::new(message([user("ann")]));
    accept_as(&store, &[Arc::clone(&waits)], false).await;
    accept(&store, &[Arc::clone(&sent)]).await;
    deliver(&store, &sent).await;
    let report = ReadReport {
        app: APP.into(),
        user: "ann".into(),
        what: messages([waits.id, sent.id]),
        at: now(),
        clears: false,
    };
    let outcome = store.mark_read(&report).await.unwrap();
    let expected = ReadOutcome {
        stopped: 1,
        ..ReadOutcome::default()
    };
    assert_eq!(outcome, expected);
    assert_eq!(count_read(&mut connection).await, 1);
    let users = "SELECT count(*) FROM users";
    assert_eq!(number(&mut connection, users).await, 0);
}

/// Two devices report at the same time, and both notifications disappear.
#[tokio::test]
async fn reports_at_the_same_time_all_count() {
    let database = TestDatabase::new();
    let nodes = [database.open().await, database.open().await];
    let ids: Vec<_> = (0..10).map(|_| MessageId::new()).collect();
    let report = |(index, id): (usize, &MessageId)| {
        let store = &nodes[index % 2];
        read(store, "ann", messages([*id]))
    };
    futures_util::future::join_all(ids.iter().enumerate().map(report)).await;
    let left: BTreeSet<_> = clears(&nodes[0], "ann").await.into_iter().collect();
    assert_eq!(left, ids.into_iter().map(ReplaceId::from).collect());
}

/// The time to open a message is over at once.
#[tokio::test]
async fn what_was_read_needs_no_fallback() {
    use crate::{
        config::{App, Config, FallbackConfig},
        message::Options,
        store::StoreOptions,
        telemetry::Metrics,
        webhooks::EventBuilder,
    };

    let mut config = Config::for_tests("/unused".as_ref());
    let mut shop = App::for_tests(APP);
    shop.fallback = Some(FallbackConfig {});
    config.apps.insert(APP.into(), shop.into());
    let options = StoreOptions {
        lease_duration: std::time::Duration::from_secs(30),
        events: EventBuilder::new(&config.apps, &config.webhooks),
        metrics: Metrics::default(),
    };
    let database = TestDatabase::new();
    let store = database.open_with(options).await.unwrap();
    let mut connection = database.connect().await;
    let sent = Arc::new(Message {
        options: Some(Box::new(Options {
            fallback_after: Some(300),
            ..Options::default()
        })),
        ..message([user("ann")])
    });
    accept(&store, &[Arc::clone(&sent)]).await;
    deliver(&store, &sent).await;
    let count = "SELECT count(*) FROM event_batches WHERE body LIKE '%message.fallback%'";
    assert_eq!(number(&mut connection, count).await, 1);
    read(&store, "ann", messages([sent.id])).await;
    assert_eq!(number(&mut connection, count).await, 0);
}

/// Text that both databases write in the same form, whatever the ID of a user has.
#[tokio::test]
async fn finds_any_user_by_a_key() {
    let store = TestDatabase::new().open().await;
    let names = ["a\"b", "a\\b", "ü", "ann, ben", "[\"ann\"]", "tab\t"];
    for (number, name) in (1..).zip(names) {
        let waits = keyed(number, [user("first"), user(name)]);
        accept_as(&store, &[waits], false).await;
        let outcome = read(&store, name, key(number)).await;
        assert_eq!(outcome.stopped, 1, "{name}");
    }
}
