//! What the API and background work read and change: devices, messages, events, alerts and erasures.

mod alerts;
mod chores;
mod devices;
mod erasure;
mod events;
mod messages;

use serde_json::Value;
use sqlx::{AnyConnection, AssertSqlSafe, Executor, Row};

use crate::{
    message::{Counts, Ended, Message},
    model::{MessageId, Millis, NodeId, Status, now},
    reason::Reason,
    store::{Engine, Queue, Store, testing::TestDatabase},
};

/// A database with one node, and a connection that reads and writes rows as other nodes would.
struct Setup {
    database: TestDatabase,
    store: Store,
    connection: AnyConnection,
}

impl Setup {
    async fn new() -> Self {
        let database = TestDatabase::new();
        Self {
            store: database.open().await,
            connection: database.connect().await,
            database,
        }
    }

    /// The first column of the first row.
    async fn number(&mut self, sql: &'static str) -> i64 {
        let row = sqlx::query(sql).fetch_one(&mut self.connection);
        row.await.unwrap().get(0)
    }

    async fn execute(&mut self, sql: &'static str) {
        self.connection.execute(sql).await.unwrap();
    }

    /// Inserts rows from `n`, which has the numbers from 1 to `count` as `i`, and as `id` one for each
    /// that begins with the time `at`, also in `$2`.
    async fn insert_many(&mut self, count: i64, at: Millis, insert: &str) {
        let numbers = match self.store.engine {
            Engine::Sqlite => {
                "WITH RECURSIVE i(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM i WHERE i < $1), \
                 n AS (SELECT i, unhex(printf('%012x%020x', $2, i)) AS id FROM i)"
            }
            Engine::Postgres => {
                "WITH n AS (SELECT i, decode(lpad(to_hex($2::bigint), 12, '0') \
                 || lpad(to_hex(i), 20, '0'), 'hex') AS id FROM generate_series(1, $1::bigint) i)"
            }
        };
        let query = sqlx::query(AssertSqlSafe(format!("{numbers} {insert}")));
        let query = query.bind(count).bind(at);
        query.execute(&mut self.connection).await.unwrap();
    }

    /// All stored events, as type and data.
    async fn events(&mut self) -> Vec<(String, Value)> {
        let query = "SELECT body FROM event_batches ORDER BY id";
        let rows = self.connection.fetch_all(query).await.unwrap();
        let mut events = Vec::new();
        for row in &rows {
            let body: Value = serde_json::from_str(row.get(0)).unwrap();
            for event in body["data"]["events"].as_array().unwrap() {
                let kind = event["type"].as_str().unwrap().to_owned();
                events.push((kind, event["data"].clone()));
            }
        }
        events
    }

    /// The row that a request leaves. `due_at` is `None` when only waiting deliveries are left.
    async fn open_message(
        &mut self,
        message: &Message,
        lease: Option<NodeId>,
        due_at: Option<Millis>,
    ) {
        let query = sqlx::query(
            "INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count, \
             category, urgency, expires_at, content, story) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        );
        let query = query
            .bind(message.id.0.to_vec())
            .bind(&*message.app)
            .bind(message.lane.number())
            .bind(lease)
            .bind(due_at)
            .bind(serde_json::to_string(&message.recipients).unwrap())
            .bind(message.recipients.len() as i64)
            .bind(message.category.as_deref())
            .bind(message.urgency.number())
            .bind(message.expires_at)
            .bind(serde_json::to_string(&message.content).unwrap())
            .bind(message.story.stored());
        query.execute(&mut self.connection).await.unwrap();
    }

    /// A delivery that waits, with its number in the row of the message.
    async fn waiting(&mut self, id: MessageId, user: &str, device: &str, lease: Option<NodeId>) {
        let query = sqlx::query(
            "INSERT INTO waiting (message_id, user_id, device_id, lane, lease, due_at, reason, tries, \
             story) VALUES ($1, $2, $3, 1, $4, $5, 'provider_busy', 1, '[[\"sent\",1]]')",
        );
        let query = query.bind(id.0.to_vec()).bind(user).bind(device);
        let query = query.bind(lease).bind(now());
        query.execute(&mut self.connection).await.unwrap();
        let count = sqlx::query("UPDATE open_messages SET waiting = waiting + 1 WHERE id = $1");
        let count = count.bind(id.0.to_vec());
        count.execute(&mut self.connection).await.unwrap();
    }

    async fn delivery(&mut self, id: MessageId, ended: &Ended) {
        let query = sqlx::query(
            "INSERT INTO deliveries (message_id, user_id, device_id, provider, status, reason, tries, \
             finished_at, took, story) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        );
        let query = query
            .bind(id.0.to_vec())
            .bind(&*ended.user)
            .bind(&*ended.device)
            .bind(ended.provider.map(|provider| provider.number()))
            .bind(ended.status.number())
            .bind(ended.reason.map(Reason::code))
            .bind(i64::from(ended.tries))
            .bind(ended.finished_at)
            .bind(ended.took.map(i64::from))
            .bind(ended.story.stored());
        query.execute(&mut self.connection).await.unwrap();
    }

    /// A finished message with its deliveries.
    async fn finished(&mut self, message: &Message, deliveries: &[Ended], finished_at: Millis) {
        let ends = deliveries.iter().map(|ended| (ended.status, ended.reason));
        let (status, reason) = crate::message::end_of(ends);
        let counts = Counts::of(deliveries);
        let query = sqlx::query(
            "INSERT INTO messages (id, app, category, urgency, status, reason, recipients, accepted, \
             failed, stopped, finished_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        );
        let query = query
            .bind(message.id.0.to_vec())
            .bind(&*message.app)
            .bind(message.category.as_deref())
            .bind(message.urgency.number())
            .bind(status.number())
            .bind(reason.map(Reason::code))
            .bind(message.recipients.len() as i64)
            .bind(i64::from(counts.accepted))
            .bind(i64::from(counts.failed))
            .bind(i64::from(counts.stopped))
            .bind(finished_at);
        query.execute(&mut self.connection).await.unwrap();
        for ended in deliveries {
            self.delivery(message.id, ended).await;
        }
    }
}

fn accepted(user: &str, device: &str) -> Ended {
    crate::testing::ended(user, device, Status::Accepted, None)
}
