//! Both databases understand the statements, and none reads all of a large table. A new statement
//! belongs in one of the lists.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use sqlx::{AnyConnection, AssertSqlSafe, Executor, Row};

use super::super::{
    Engine, Store, activities, alerts, audience, campaigns, chores, clears, confirm, counters,
    devices, erasure, events, fallback, import, messages, segments, socket,
    sql::{self, PlanKind, Sql},
    subscriptions, templates,
    testing::TestDatabase,
    tracking, users,
};
use crate::{
    message::Message,
    model::{Lane, ReplaceId},
    testing::{message, user},
};

/// All statements collected from every store module.
const ALL_PLANS: &[&[(PlanKind, Sql)]] = &[
    sql::PLANS,
    devices::PLANS,
    events::PLANS,
    alerts::PLANS,
    erasure::PLANS,
    chores::PLANS,
    messages::PLANS,
    subscriptions::PLANS,
    segments::PLANS,
    audience::PLANS,
    campaigns::PLANS,
    import::PLANS,
    templates::PLANS,
    activities::PLANS,
    users::PLANS,
    counters::PLANS,
    tracking::PLANS,
    fallback::PLANS,
    clears::PLANS,
    socket::PLANS,
    confirm::PLANS,
];

fn plans_of(kind: PlanKind) -> Vec<Sql> {
    ALL_PLANS
        .iter()
        .flat_map(|list| list.iter())
        .filter(|(other, _)| *other == kind)
        .map(|(_, statement)| *statement)
        .collect()
}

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
    "subscriptions",
    "segments",
    "campaigns",
    "campaign_parts",
    "campaign_counts",
    "campaign_tracking",
    "users",
    "user_counters",
    "templates",
    "activities",
    "activity_channels",
    "socket_connections",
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
    for (_, statement) in ALL_PLANS.iter().flat_map(|list| list.iter()) {
        plan(&mut connection, store.engine, statement).await;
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
    for statement in plans_of(PlanKind::Reader) {
        check_plan(&mut connection, engine, &statement).await;
    }
}

/// These connections keep their plans, so those of empty tables are used when the tables have grown.
async fn check_batches(store: &Store) {
    let engine = store.engine;
    let mut connection = store.loader(Lane::Direct).acquire().await.unwrap();
    for statement in plans_of(PlanKind::Batch) {
        check_plan(&mut connection, engine, &statement).await;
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
    for statement in plans_of(PlanKind::Queue)
        .into_iter()
        .filter(|_| engine == Engine::Sqlite)
    {
        let steps = plan(&mut connection, engine, &statement).await;
        let reads_table = |step: &&String| {
            let queues = [
                "open_messages",
                "waiting",
                "event_batches",
                "campaign_parts",
            ];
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
            "users_old",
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
        "INSERT INTO subscriptions (app, topic, user_id, device_id, created_at) \
         SELECT CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, 'topic-' || (i % 5), 'u' || i, 'd', 1 FROM n",
        "INSERT INTO segments (app, name, filter, updated_at) \
         SELECT CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, 'seg-' || i, '{\"platform\":[\"ios\"]}', 1 FROM n",
        "INSERT INTO templates (app, name, version, languages, updated_at) \
         SELECT CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, 'tpl-' || i, 1, '{\"en\":{\"title\":\"Hi\"}}', 1 FROM n",
        "INSERT INTO campaigns (id, app, audience, content, urgency, lifetime, status, progress_at) \
         SELECT ID, CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, '\"everyone\"', '{\"text\":\"hi\"}', \
         1, 60000, CASE WHEN i % 5 = 0 THEN 1 ELSE 3 END, CASE WHEN i % 5 = 0 THEN i END FROM n",
        "INSERT INTO campaign_parts (campaign_id, number, provider, starts_at, due_at, state) \
         SELECT ID, 0, 1, i, i, CASE WHEN i % 5 = 0 THEN 0 ELSE 2 END FROM n",
        "INSERT INTO campaign_counts (campaign_id, status, reason, count) \
         SELECT ID, 1, '', 10 FROM n",
        "INSERT INTO campaign_tracking (campaign_id, part, batch, delivered, opened) \
         SELECT ID, 0, 0, ID, ID FROM n",
        "INSERT INTO activities (app, user_id, device_id, kind, name, token, expires_at) \
         SELECT CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, 'u' || i, 'd', 'Delivery', \
         CASE WHEN i % 2 = 0 THEN '' ELSE 'act-' || (i % 50) END, 'aa' || i, 9999999999999 FROM n",
        "INSERT INTO activity_channels (app, name, environment, channel_id, stores, created_at) \
         SELECT CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, 'chan-' || i, 0, \
         'Y2hhbi0' || i, i % 2, i FROM n",
        "INSERT INTO users (app, user_id, preferences, old_at) \
         SELECT CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, 'u' || i, \
         '{\"news\":[0,1798500000000]}', CASE WHEN i % 3 = 0 THEN i END FROM n",
        "INSERT INTO user_counters (app, user_id, name, window_start, count, last_source) \
         SELECT CASE WHEN i % 2 = 0 THEN 'shop' ELSE 'blog' END, 'u' || i, \
         CASE WHEN i % 2 = 0 THEN 'limit:news' ELSE 'group:chat' END, i, 1, ID FROM n",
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
