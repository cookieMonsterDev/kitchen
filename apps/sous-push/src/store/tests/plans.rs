//! Both databases understand the statements, and none reads all of a large table. A new statement
//! belongs in one of the lists.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use sqlx::{AnyConnection, AssertSqlSafe, Executor, Row};

use super::super::{
    Engine, Store, alerts, chores, devices, erasure, events, messages,
    sql::{self, Sql},
    testing::TestDatabase,
};
use crate::{
    message::Message,
    model::{Lane, ReplaceId},
    testing::{message, user},
};

/// Those of the writer and of the loader, for which PostgreSQL has the same settings.
const OF_BATCHES: &[Sql] = &[
    sql::ACCEPT,
    sql::KEYS,
    sql::FIND_KEYS,
    sql::LOAD,
    sql::HANDLED_BEFORE,
    sql::CLOSE,
    sql::HISTORY,
    sql::RESULTS,
    sql::STORE_WAITS,
    sql::END_WAITS,
    sql::COUNT_RESULTS,
    sql::ENDS,
    sql::LOCK,
    sql::LOCK_WAITS,
    sql::TAKE_URGENT_MESSAGES,
    sql::TAKE_DIRECT_MESSAGES,
    sql::TAKE_URGENT_WAITING,
    sql::TAKE_DIRECT_WAITING,
    sql::REPLACED,
    sql::FIND_OPEN,
    sql::FIND_FINISHED,
    sql::FIND_WAITS,
    sql::RENEW,
    sql::RETIRE,
    sql::RELEASE,
    sql::RELEASE_WAITS,
    sql::RELEASE_EVENTS,
    sql::RELEASE_ACCEPTED,
    sql::PUT_OFF,
    sql::PUT_OFF_WAITS,
    devices::FORGET_ADDRESSES,
    devices::REGISTER,
    devices::FIND_EXCESS,
    devices::REMOVE_ONE,
    devices::REMOVE,
    devices::FIND_ADDRESSES,
    events::INSERT_EVENTS,
    events::TAKE_EVENTS,
    events::UNDO_TAKE,
    events::DELETE_EVENTS,
    events::PUT_EVENTS_BACK,
    events::REDELIVER,
    alerts::BEGIN_ALERT,
    alerts::END_ALERT,
    erasure::ERASE_DEVICES,
    erasure::ERASE_DELIVERIES,
    erasure::END_WAITING,
    erasure::FIND_WAITING,
    erasure::FIND_ENDED,
    chores::TAKE_CHORE,
    chores::DELETE_SOME_DELIVERIES,
    chores::DELETE_DELIVERIES,
    chores::DELETE_MESSAGES,
    chores::DELETE_EVENT_BATCHES,
    chores::DELETE_DEVICES,
    chores::DELETE_KEYS,
];

const OF_READERS: &[Sql] = &[
    sql::FIND_LEASED_MESSAGES,
    sql::FIND_LEASED_WAITS,
    sql::FIND_LEASED_EVENTS,
    devices::DEVICES,
    devices::DEVICE,
    messages::MESSAGE,
    messages::LIST,
    messages::FIND_LIST_END,
    messages::DELIVERIES,
    messages::USER_DELIVERIES,
    events::FIND_DUE_EVENTS,
    events::LIST_EVENTS,
    alerts::ALERTS,
    erasure::FIND_PAGE_END,
    erasure::FIND_RECIPIENTS,
    erasure::FIND_DELIVERIES,
    erasure::FIND_EVENT_BATCHES,
    erasure::FIND_ERASED,
    chores::OLD_MESSAGES,
    chores::OLD_EVENT_BATCHES,
];

/// These read what waits, and only from its indexes.
const OF_QUEUES: &[Sql] = &[sql::NEXT_DUE, sql::QUEUES];

/// These read all of a table that has a few rows.
const OF_SMALL_TABLES: &[Sql] = &[sql::RELEASE_CHORES, alerts::END_SILENT_ALERTS];

const TABLES: &[&str] = &[
    "nodes",
    "devices",
    "open_messages",
    "waiting",
    "messages",
    "deliveries",
    "idempotency_keys",
    "event_batches",
    "provider_alerts",
    "erasures",
    "chores",
];

async fn plan(connection: &mut AnyConnection, engine: Engine, statement: &Sql) -> Vec<String> {
    let text = statement.text(engine);
    let explain = match engine {
        Engine::Sqlite => "EXPLAIN QUERY PLAN",
        Engine::Postgres => "EXPLAIN (GENERIC_PLAN)",
    };
    let steps = connection.fetch_all(AssertSqlSafe(format!("{explain} {text}")));
    let steps = steps
        .await
        .unwrap_or_else(|error| panic!("{error}: {text}"));
    steps.iter().map(|step| step.get(step.len() - 1)).collect()
}

/// The nodes of the previous version go on after the first one of a new version changed the tables.
#[tokio::test]
async fn both_databases_understand_the_statements_after_a_later_migration() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    for table in TABLES {
        let change = format!("ALTER TABLE {table} ADD COLUMN later TEXT");
        connection.execute(AssertSqlSafe(change)).await.unwrap();
    }
    for statement in [OF_BATCHES, OF_READERS, OF_QUEUES, OF_SMALL_TABLES].concat() {
        plan(&mut connection, store.engine, &statement).await;
    }
}

#[tokio::test]
async fn no_statement_reads_all_of_a_large_table() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let engine = store.engine;
    check_batches(&store).await;
    // PostgreSQL expects some rows in a new table, but not in one that it knows to be empty.
    let mut connection = database.connect().await;
    connection.execute("ANALYZE").await.unwrap();
    check_batches(&store).await;
    fill(&store).await;
    check_batches(&store).await;
    let mut connection = store.readers.acquire().await.unwrap();
    for statement in OF_READERS {
        check_plan(&mut connection, engine, statement).await;
    }
}

/// These connections keep their plans, so those of empty tables are used when the tables have grown.
async fn check_batches(store: &Store) {
    let engine = store.engine;
    let mut connection = store.loader(Lane::Direct).acquire().await.unwrap();
    for statement in OF_BATCHES {
        check_plan(&mut connection, engine, statement).await;
    }
    // Many rows can have the same replace key.
    let steps = plan(&mut connection, engine, &sql::REPLACED).await;
    let finds_user = |step: &&String| match engine {
        Engine::Sqlite => step.contains("_replace (replace_id=? AND user_id=?"),
        Engine::Postgres => {
            step.contains("Index Cond: ((replace_id = ") && step.contains(" (user_id = ")
        }
    };
    let count = steps.iter().filter(finds_user).count();
    assert_eq!(count, 3, "{steps:#?}");
    // PostgreSQL decides that by how much of a table was changed lately.
    for statement in OF_QUEUES.iter().filter(|_| engine == Engine::Sqlite) {
        let steps = plan(&mut connection, engine, statement).await;
        let reads_table = |step: &&String| {
            let queues = ["open_messages", "waiting", "event_batches"];
            queues.iter().any(|queue| step.contains(queue)) && !step.contains("COVERING INDEX")
        };
        assert_eq!(steps.iter().find(reads_table), None, "{steps:#?}");
    }
}

async fn check_plan(connection: &mut AnyConnection, engine: Engine, statement: &Sql) {
    let steps = plan(connection, engine, statement).await;
    let is_result = |source: &str| {
        let makers = ["CO-ROUTINE", "MATERIALIZE"];
        makers
            .iter()
            .any(|maker| steps.contains(&format!("{maker} {source}")))
    };
    // Users who are being erased and nodes are few. The scans of the indexes have a limit.
    let is_small = |source: &str| {
        let sources = [
            "VIRTUAL TABLE",
            "CONSTANT ROW",
            "erasures",
            "nodes",
            "idempotency_keys_age",
            "devices_removed",
        ];
        sources.iter().any(|other| source.contains(other))
    };
    let reads_all = |(step, next): &(&String, &str)| match engine {
        Engine::Sqlite => step
            .strip_prefix("SCAN ")
            .is_some_and(|source| !is_small(source) && !is_result(source)),
        Engine::Postgres => {
            let reads_index = step.contains("Index Scan") || step.contains("Index Only Scan");
            let reads_all_of_index = reads_index && !next.contains("Index Cond: ");
            (step.contains("Seq Scan") || reads_all_of_index) && !is_small(step)
        }
    };
    let next = steps.iter().skip(1).map(String::as_str).chain([""]);
    let step = steps.iter().zip(next).find(reads_all);
    assert_eq!(step, None, "{}\n{steps:#?}", statement.text(engine));
}

/// Adds 10,000 rows to each table that can have many, and 100,000 deliveries.
async fn fill(store: &Store) {
    for rows in [
        "INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count, urgency, \
         expires_at, content, replace_id) SELECT ID, 'shop', i % 2, CASE WHEN i % 3 = 0 THEN 1 END, i, \
         '[[\"u\"]]', 1, 1, 1, '{}', ID FROM n",
        "INSERT INTO waiting (message_id, user_id, device_id, lane, lease, due_at, reason, tries, \
         replace_id, story) SELECT ID, 'u' || i, 'd', i % 2, CASE WHEN i % 3 = 0 THEN 1 END, i, \
         'speed_limit', 1, ID, '[]' FROM n",
        "INSERT INTO messages SELECT ID, 'shop', NULL, 1, 1, NULL, 1, 1, 0, 0, i, NULL FROM n",
        "INSERT INTO deliveries (message_id, user_id, device_id, status, tries, finished_at, replace_id) \
         SELECT ID, 'u' || i || '-' || j, 'd', 1, 1, i, ID \
         FROM n CROSS JOIN (SELECT i AS j FROM n WHERE i <= 10) others",
        "INSERT INTO devices (app, user_id, device_id, platform, provider, address, address_hash, \
         created_at, registered_at, changed_at) SELECT 'shop', 'u' || i, 'd', 1, 1, 't' || i, ID, 1, \
         1, 1 FROM n",
        "INSERT INTO devices (app, user_id, device_id, platform, provider, created_at, \
         registered_at, changed_at, removed_at) SELECT 'blog', 'u' || i, 'd', 1, 1, 1, 1, 1, i FROM n",
        "INSERT INTO idempotency_keys SELECT ID, ID, ID, 1 FROM n",
        "INSERT INTO event_batches (id, webhook, lane, due_at, event_count, body) \
         SELECT ID, 'main', 1, i, 1, '{}' FROM n",
        "INSERT INTO provider_alerts SELECT 'shop', 3, 's' || i, 'no_answer', 1, 1, 1 FROM n",
    ] {
        insert(store, 10_000, rows).await;
    }
    let mut connection = store.writer.connect().await;
    connection.execute("ANALYZE").await.unwrap();
}

/// Inserts a row for each `i` of `n` from 1 to `count`. `ID` is a message ID with this number.
async fn insert(store: &Store, count: u32, rows: &str) {
    let (numbers, id) = match store.engine {
        Engine::Sqlite => (
            format!("RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})"),
            "unhex(printf('%032x', i))",
        ),
        Engine::Postgres => (
            format!("n(i) AS (SELECT generate_series(1, {count}))"),
            "decode(lpad(to_hex(i), 32, '0'), 'hex')",
        ),
    };
    let rows = format!("WITH {numbers} {}", rows.replace("ID", id));
    let mut connection = store.writer.connect().await;
    connection.execute(AssertSqlSafe(rows)).await.unwrap();
}

/// The tables get these rows after PostgreSQL made its plan. It would then take minutes to compare each
/// row with each recipient, or to read the recipients of all messages.
#[tokio::test]
async fn a_replace_key_that_many_messages_have_does_not_make_one_slow() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let newest = Arc::new(Message {
        replace_id: Some(ReplaceId([7; 16])),
        ..message((1..=1_000).map(|number| user(&format!("u{number}"))))
    });
    for _ in 0..10 {
        store.replace_older(&[Arc::clone(&newest)]).await.unwrap();
    }
    let key = match store.engine {
        Engine::Sqlite => format!("unhex('{}')", "07".repeat(16)),
        Engine::Postgres => format!("decode('{}', 'hex')", "07".repeat(16)),
    };
    let recipients: Vec<_> = (1..=1_000).map(|number| [format!("u{number}")]).collect();
    let recipients = serde_json::to_string(&recipients).unwrap();
    let messages = format!(
        "INSERT INTO open_messages (id, app, lane, lease, recipients, recipient_count, urgency, \
         expires_at, content, replace_id) \
         SELECT ID, 'shop', 1, 1, '{recipients}', 1000, 1, 1, '{{}}', {key} FROM n"
    );
    insert(&store, 400, &messages).await;
    let waits = format!(
        "INSERT INTO waiting (message_id, user_id, device_id, lane, due_at, reason, tries, replace_id, \
         story) SELECT ID, 'other' || i, 'd', 1, 1, 'speed_limit', 1, {key}, '[]' FROM n"
    );
    insert(&store, 100_000, &waits).await;
    let deliveries = format!(
        "INSERT INTO deliveries (message_id, user_id, device_id, status, tries, finished_at, replace_id) \
         SELECT ID, 'other' || i, 'd', 1, 1, 1, {key} FROM n"
    );
    insert(&store, 100_000, &deliveries).await;
    let start = Instant::now();
    store.replace_older(&[newest]).await.unwrap();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "{took:?}");
}
