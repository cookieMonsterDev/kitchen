//! Rows that a node takes but cannot read, because of another version or of damage.

use std::{sync::Arc, time::Duration};

use kitchen_telemetry::testing::Logs;
use sqlx::{AnyConnection, AssertSqlSafe, Executor, Row};

use super::{accept, accept_as, number, store_waits, text};
use crate::{
    message::Message,
    model::{Lane, MessageId, Millis, millis, now},
    reason::StoredReason,
    store::{
        DueWait, Engine, MessageFilter, Page, Store, Stuck, testing::TestDatabase,
        writer::testing::LostAnswer,
    },
    story::Story,
    testing::{message, user_device},
};

const MINUTE: Millis = 60_000;

fn messages(count: usize) -> Vec<Arc<Message>> {
    let users = || [user_device("ann", "phone"), user_device("bob", "phone")];
    let messages = (0..count).map(|_| Arc::new(message(users())));
    messages.collect()
}

async fn run(connection: &mut AnyConnection, statement: &str) {
    let statement = AssertSqlSafe(statement.to_owned());
    connection.execute(statement).await.unwrap();
}

/// Makes all messages expire now, and all rows due.
async fn expire(connection: &mut AnyConnection) {
    let at = now() - 1;
    run(
        connection,
        &format!("UPDATE open_messages SET expires_at = {at}"),
    )
    .await;
    make_due(connection).await;
}

async fn make_due(connection: &mut AnyConnection) {
    let statement = "UPDATE open_messages SET due_at = 1 WHERE due_at IS NOT NULL";
    run(connection, statement).await;
    run(connection, "UPDATE waiting SET due_at = 1").await;
}

async fn take(store: &Store) -> (Vec<Message>, Vec<DueWait>) {
    let messages = store.take_messages_now(Lane::Direct, 9).await.unwrap();
    let waits = store.take_waiting_now(Lane::Direct, 9).await.unwrap();
    (messages, waits)
}

/// Status, reason, recipients and failed deliveries of the finished messages.
async fn history(connection: &mut AnyConnection) -> Vec<(i64, String, i64, i64)> {
    let query = "SELECT status, reason, recipients, failed FROM messages ORDER BY id";
    let rows = connection.fetch_all(query).await.unwrap();
    let rows = rows.iter();
    rows.map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect()
}

const CODE: &str = "stored_data_unreadable";

/// Statements that damage a message or make it one of another version.
const DAMAGE: [&str; 3] = [
    "UPDATE open_messages SET content = '{'",
    "UPDATE open_messages SET content = '\"x\"'",
    "UPDATE open_messages SET urgency = 9",
];

#[tokio::test]
async fn a_message_that_cannot_be_read_is_told_once_with_its_id() {
    let (logs, _guards) = Logs::collect();
    let database = TestDatabase::new();
    let (first, second) = (database.open().await, database.open().await);
    let messages = messages(1);
    accept_as(&first, &messages, false).await;
    let mut connection = database.connect().await;
    let change = "UPDATE open_messages SET urgency = 9";
    connection.execute(change).await.unwrap();
    for store in [&first, &second] {
        let taken = store.take_messages_now(Lane::Direct, 1).await.unwrap();
        assert_eq!(taken.len(), 0);
        store.leave().await.unwrap();
    }
    let lines = logs.lines().into_iter();
    let lines: Vec<_> = lines
        .filter(|line| line.contains("cannot read a message"))
        .collect();
    let id = messages[0].id.to_string();
    let with_id = lines.iter().filter(|line| line.contains(&id)).count();
    assert_eq!((lines.len(), with_id), (1, 1), "{lines:#?}");
}

/// Another version stored them in another form.
#[tokio::test]
async fn a_message_that_cannot_be_read_keeps_its_content_out_of_the_logs() {
    for column in ["content", "recipients"] {
        let (logs, _guards) = Logs::collect();
        let database = TestDatabase::new();
        let store = database.open().await;
        accept_as(&store, &messages(1), false).await;
        let mut connection = database.connect().await;
        let update = format!("UPDATE open_messages SET {column} = '\"very private\"'");
        run(&mut connection, &update).await;
        assert_eq!(take(&store).await.0.len(), 0);
        let lines = logs.lines().join("\n");
        assert!(lines.contains("cannot read a message"), "{lines}");
        assert!(!lines.contains("very private"), "{lines}");
    }
}

/// Such as one that a newer node stored during a rolling update.
#[tokio::test]
async fn an_unknown_message_does_not_hold_the_others_back() {
    let database = TestDatabase::new();
    let store = database.open().await;
    accept_as(&store, &messages(3), false).await;
    let mut connection = database.connect().await;
    let first = "UPDATE open_messages SET urgency = 99 \
                 WHERE id = (SELECT id FROM open_messages ORDER BY id LIMIT 1)";
    run(&mut connection, first).await;
    assert_eq!(take(&store).await.0.len(), 2);
}

/// The next result of the delivery stores a new one.
#[tokio::test]
async fn work_goes_on_without_a_story_that_cannot_be_read() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = messages(2);
    accept_as(&store, &messages[..1], false).await;
    accept(&store, &messages[1..]).await;
    store_waits(&store, &messages[1..], now()).await;
    let (logs, _guards) = Logs::collect();
    for table in ["open_messages", "waiting"] {
        run(&mut connection, &format!("UPDATE {table} SET story = '{{'")).await;
    }
    let (taken, waits) = take(&store).await;
    assert_eq!((taken.len(), taken[0].story.entries().len()), (1, 0));
    assert_eq!((waits.len(), waits[0].story.entries().len()), (1, 0));
    let logs = logs.lines();
    for message in &messages {
        let id = message.id.to_string();
        let lines = logs.iter().filter(|line| line.contains(&id));
        assert_eq!(lines.count(), 1, "{logs:?}");
    }
}

#[tokio::test]
async fn a_message_that_cannot_be_read_waits_for_a_node_that_can() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = messages(2);
    accept_as(&store, &messages[..1], false).await;
    accept(&store, &messages[1..]).await;
    store_waits(&store, &messages[1..], now()).await;
    run(&mut connection, "UPDATE open_messages SET urgency = 9").await;
    for _ in 0..3 {
        make_due(&mut connection).await;
        let before = now();
        let (taken, waits) = take(&store).await;
        assert_eq!((taken.len(), waits.len()), (0, 0));
        let due = store.next_due().await.unwrap();
        for due in [due.messages, due.waiting] {
            let due = due.unwrap();
            assert!((before + MINUTE..=now() + MINUTE).contains(&due), "{due}");
        }
    }
    let reason = "SELECT count(*) FROM waiting WHERE reason = 'stored_data_unreadable'";
    assert_eq!(number(&mut connection, reason).await, 1);

    // The story tells it once, and everything else is as before.
    run(&mut connection, "UPDATE open_messages SET urgency = 1").await;
    make_due(&mut connection).await;
    let (taken, waits) = take(&store).await;
    assert_eq!(
        (taken[0].id, waits[0].message.id),
        (messages[0].id, messages[1].id)
    );
    assert_eq!(taken[0].recipients, messages[0].recipients);
    assert_eq!(waits[0].tries, 1);
    let stories = [
        ("server_busy", &taken[0].story),
        ("speed_limit", &waits[0].story),
    ];
    for (first, story) in stories {
        let reasons = story.entries().iter().map(|entry| entry.reason.as_ref());
        let reasons: Vec<_> = reasons.map(|reason| reason.unwrap().code()).collect();
        assert_eq!(reasons, [first, CODE]);
    }
}

#[tokio::test]
async fn a_message_with_damaged_content_keeps_no_other_wait_back() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let messages = messages(2);
    accept(&store, &messages).await;
    store_waits(&store, &messages, now()).await;
    let damage = sqlx::query("UPDATE open_messages SET content = '{' WHERE id = $1");
    let damage = damage.bind(messages[0].id.0.to_vec());
    let mut connection = database.connect().await;
    damage.execute(&mut connection).await.unwrap();
    let waits = store.take_waiting_now(Lane::Direct, 9).await;
    let waits = waits.map(|waits| waits.len());
    assert!(matches!(waits, Ok(1)), "{waits:?}");
}

#[tokio::test]
async fn a_message_that_expires_unread_ends_with_the_true_reason() {
    for damage in DAMAGE {
        let database = TestDatabase::new();
        let store = database.open().await;
        let mut connection = database.connect().await;
        accept_as(&store, &messages(1), false).await;
        run(&mut connection, damage).await;
        expire(&mut connection).await;
        assert_eq!(take(&store).await.0.len(), 0);
        let expected = (2, CODE.to_owned(), 2, 2);
        assert_eq!(history(&mut connection).await, [expected], "{damage}");
        let deliveries = "SELECT count(*) FROM deliveries WHERE status = 2 AND tries = 0 \
                          AND reason = 'stored_data_unreadable'";
        assert_eq!(number(&mut connection, deliveries).await, 2);
        let open = "SELECT count(*) FROM open_messages";
        assert_eq!(number(&mut connection, open).await, 0);
        let event = "SELECT count(*) FROM event_batches WHERE lease IS NULL \
                     AND body LIKE '%message.failed%' AND body LIKE '%stored_data_unreadable%'";
        assert_eq!(number(&mut connection, event).await, 1);
        // This version can read what it stored about the end.
        let page = Page {
            limit: 9,
            after: None,
        };
        let (app, all) = ("shop".into(), MessageFilter::default());
        let list = store.messages(&app, &all, page).await;
        assert_eq!(list.unwrap().messages.len(), 1, "{damage}");
        assert!(store.unclaimed.is_empty());
    }
}

/// Nobody knows for whom it was, so it has no deliveries.
#[tokio::test]
async fn a_message_without_readable_recipients_ends_too() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    accept_as(&store, &messages(1), false).await;
    run(
        &mut connection,
        "UPDATE open_messages SET recipients = '\"x\"'",
    )
    .await;
    expire(&mut connection).await;
    assert_eq!(take(&store).await.0.len(), 0);
    let expected = (2, CODE.to_owned(), 2, 0);
    assert_eq!(history(&mut connection).await, [expected]);
    let deliveries = "SELECT count(*) FROM deliveries";
    assert_eq!(number(&mut connection, deliveries).await, 0);
}

#[tokio::test]
async fn a_wait_that_expires_unread_ends_with_the_true_reason() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = messages(2);
    accept(&store, &messages).await;
    store_waits(&store, &messages, now()).await;
    run(&mut connection, "UPDATE open_messages SET content = '{'").await;
    run(&mut connection, "UPDATE waiting SET tries = 3").await;
    expire(&mut connection).await;
    assert_eq!(take(&store).await.1.len(), 0);
    let expected = (2, CODE.to_owned(), 2, 1);
    assert_eq!(history(&mut connection).await, [expected.clone(), expected]);
    let deliveries = "SELECT count(*) FROM deliveries WHERE user_id = 'ann' AND status = 2 \
                      AND reason = 'stored_data_unreadable' AND tries = 3 \
                      AND story LIKE '%speed_limit%'";
    assert_eq!(number(&mut connection, deliveries).await, 2);
    let left = "SELECT (SELECT count(*) FROM waiting) + (SELECT count(*) FROM open_messages)";
    assert_eq!(number(&mut connection, left).await, 0);
}

/// Its counts are damaged as well.
#[tokio::test]
async fn a_message_that_cannot_even_end_stops_no_other_one() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = messages(4);
    accept_as(&store, &messages, false).await;
    let damage = |set: &str, position: usize| {
        let id = messages[position].id.hex();
        let id = match store.engine {
            Engine::Sqlite => format!("x'{id:?}'"),
            Engine::Postgres => format!("decode('{id:?}', 'hex')"),
        };
        format!("UPDATE open_messages SET {set} WHERE id = {id}")
    };
    let expired = format!("content = '{{', expires_at = {}", now() - 1);
    for position in [0, 1, 2] {
        run(&mut connection, &damage(&expired, position)).await;
    }
    run(&mut connection, &damage("recipient_count = -1", 1)).await;
    let (logs, _guards) = Logs::collect();
    let (taken, _) = take(&store).await;
    assert_eq!(
        taken.iter().map(|it| it.id).collect::<Vec<_>>(),
        [messages[3].id]
    );
    assert_eq!(history(&mut connection).await.len(), 2);
    let logs = logs.lines();
    let lines = logs.iter().filter(|line| line.contains("cannot end"));
    let lines: Vec<_> = lines.collect();
    let id = messages[1].id.to_string();
    assert!(
        matches!(lines[..], [line] if line.contains(&id)),
        "{logs:#?}"
    );
    // It stays with this node, and the next take does not find it again.
    assert!(store.unclaimed.is_empty());
    assert_eq!(take(&store).await.0.len(), 0);
}

/// The dispatcher can read them, but it panics each time that it handles them.
#[tokio::test]
async fn what_is_stuck_waits_for_a_minute_and_ends_when_it_expires() {
    for lost in [None, Some(LostAnswer::NotStored), Some(LostAnswer::Stored)] {
        let database = TestDatabase::new();
        let store = database.open().await;
        let mut connection = database.connect().await;
        let messages = messages(2);
        accept_as(&store, &messages[..1], false).await;
        accept(&store, &messages[1..]).await;
        store_waits(&store, &messages[1..], now()).await;
        let put_off = async |(taken, waits): (Vec<Message>, Vec<DueWait>)| {
            assert_eq!((taken.len(), waits.len()), (1, 1));
            let is_told = |story: &Story| {
                let reasons = story.entries().iter().map(|entry| entry.reason.as_ref());
                let mut codes = reasons.flatten().map(StoredReason::code);
                codes.any(|code| code == "internal_error")
            };
            let taken = taken.into_iter().map(|message| Stuck {
                is_told: is_told(&message.story),
                message: Arc::new(message),
                wait: None,
            });
            let waits = waits.into_iter().map(|wait| Stuck {
                is_told: is_told(&wait.story),
                message: wait.message,
                wait: Some((wait.user, wait.device)),
            });
            for stuck in taken.chain(waits) {
                if let Some(lost) = lost {
                    store.writer.lose_answer(0, lost);
                }
                store.put_off(store.lease().node(), stuck).await.unwrap();
            }
        };
        put_off(take(&store).await).await;
        make_due(&mut connection).await;
        let before = now();
        // Its story tells it once.
        put_off(take(&store).await).await;
        for table in ["open_messages", "waiting"] {
            let query = format!("SELECT story FROM {table} WHERE story IS NOT NULL");
            let story = text(&mut connection, &query).await.unwrap();
            assert_eq!(story.matches("internal_error").count(), 1, "{story}");
        }
        let due = store.next_due().await.unwrap();
        for due in [due.messages, due.waiting] {
            let due = due.unwrap();
            assert!((before + MINUTE..=now() + MINUTE).contains(&due), "{due}");
        }
        assert_eq!(history(&mut connection).await, []);

        expire(&mut connection).await;
        put_off(take(&store).await).await;
        let code = "internal_error".to_owned();
        let expected = [(2, code.clone(), 2, 2), (2, code, 2, 1)];
        assert_eq!(history(&mut connection).await, expected, "{lost:?}");
        let left = "SELECT (SELECT count(*) FROM waiting) + (SELECT count(*) FROM open_messages)";
        assert_eq!(number(&mut connection, left).await, 0);
        let deliveries = "SELECT count(*) FROM deliveries WHERE status = 2 \
                          AND reason = 'internal_error'";
        assert_eq!(number(&mut connection, deliveries).await, 3);
    }
}

/// Without that, a damaged time could keep a message for ever.
#[tokio::test]
async fn no_message_outlives_the_longest_expiry() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let four_weeks = millis(Duration::from_hours(28 * 24));
    for (age, count) in [(four_weeks - MINUTE, 0), (four_weeks + MINUTE, 1)] {
        let message = Message {
            id: MessageId::first_at(now() - age),
            ..message([user_device("ann", "phone")])
        };
        accept_as(&store, &[Arc::new(message)], false).await;
        let damage = format!(
            "UPDATE open_messages SET content = '{{', expires_at = {}",
            Millis::MAX
        );
        run(&mut connection, &damage).await;
        assert_eq!(take(&store).await.0.len(), 0);
        assert_eq!(history(&mut connection).await.len(), count);
    }
}

/// The transaction that ends it can fail after the one that took it.
#[tokio::test]
async fn what_could_not_end_is_found_by_the_next_take() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let messages = messages(2);
    accept_as(&store, &messages[..1], false).await;
    accept(&store, &messages[1..]).await;
    store_waits(&store, &messages[1..], now()).await;
    run(&mut connection, "UPDATE open_messages SET content = '{'").await;
    expire(&mut connection).await;
    for answer in [LostAnswer::NotStored, LostAnswer::Stored] {
        // The answer to the take comes, and the next one is lost.
        store.writer.lose_answer(1, answer);
        assert!(take(&store).await.0.is_empty());
    }
    take(&store).await;
    assert_eq!(history(&mut connection).await.len(), 2);
    assert!(store.unclaimed.is_empty());
}
