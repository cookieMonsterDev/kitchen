use std::time::Duration;

use jiff::Timestamp;
use sqlx::{AssertSqlSafe, Row, SqliteConnection, sqlite::SqliteRow};
use uuid::Uuid;

use super::{
    Lease, Leased, Queue, Store, StoreError,
    row::{decode, timestamp},
};
use crate::model::{Delivery, Event, EventStatus, NewEvent};

const COLUMNS: &str = "id, type, status, tries, last_error, created_at";

impl Store {
    /// Leases due deliveries and counts a try for each.
    pub async fn take_deliveries(
        &self,
        limit: u32,
        lease_duration: Duration,
    ) -> Result<Vec<Leased<Delivery>>, StoreError> {
        self.writer
            .run((), move |(), connection| {
                Box::pin(async move {
                    let now = Timestamp::now();
                    let token = Uuid::now_v7().simple().to_string();
                    let rows = sqlx::query(
                        "UPDATE events SET lease_token = $3, due_at = $4, tries = tries + 1 \
                         WHERE id IN (SELECT id FROM events WHERE due_at <= $1 \
                             ORDER BY due_at LIMIT $2) \
                         RETURNING id, payload, traceparent, tries",
                    )
                    .bind(now.as_millisecond())
                    .bind(limit)
                    .bind(&token)
                    .bind((now + lease_duration).as_millisecond())
                    .fetch_all(connection)
                    .await?;
                    rows.iter()
                        .map(|row| {
                            let item = delivery_from_row(row)?;
                            let lease = Lease {
                                queue: Queue::Deliveries,
                                id: item.event_id.clone(),
                                token: token.clone(),
                            };
                            Ok(Leased { lease, item })
                        })
                        .collect()
                })
            })
            .await
    }

    pub async fn record_delivered(&self, lease: &Lease) -> Result<bool, StoreError> {
        self.writer
            .run(lease.clone(), |lease, connection| {
                Box::pin(async move {
                    // `tries` is 0 when a redelivery was requested during this try, which
                    // fulfils it.
                    let updated = sqlx::query(
                        "UPDATE events SET status = 'delivered', last_error = NULL, \
                         tries = MAX(tries, 1), \
                         due_at = NULL, delivered_at = $1, lease_token = NULL \
                         WHERE id = $2 AND lease_token = $3",
                    )
                    .bind(Timestamp::now().as_millisecond())
                    .bind(&lease.id)
                    .bind(&lease.token)
                    .execute(connection)
                    .await?;
                    Ok(updated.rows_affected() == 1)
                })
            })
            .await
    }

    /// Records a failed try. Without a next try the event stays `failed` until it is
    /// redelivered.
    pub async fn record_undelivered(
        &self,
        lease: &Lease,
        error: String,
        next_try_at: Option<Timestamp>,
    ) -> Result<bool, StoreError> {
        let status = match next_try_at {
            Some(_) => EventStatus::Pending,
            None => EventStatus::Failed,
        };
        let input = (lease.clone(), error);
        self.writer
            .run(input, move |(lease, error), connection| {
                Box::pin(async move {
                    // `tries` is 0 when a redelivery was requested during this try. Its new
                    // series then starts at once.
                    let updated = sqlx::query(
                        "UPDATE events SET last_error = $1, lease_token = NULL, \
                         status = CASE WHEN tries = 0 THEN 'pending' ELSE $2 END, \
                         due_at = CASE WHEN tries = 0 THEN $3 ELSE $4 END \
                         WHERE id = $5 AND lease_token = $6",
                    )
                    .bind(error)
                    .bind(status.as_str())
                    .bind(Timestamp::now().as_millisecond())
                    .bind(next_try_at.map(Timestamp::as_millisecond))
                    .bind(&lease.id)
                    .bind(&lease.token)
                    .execute(connection)
                    .await?;
                    Ok(updated.rows_affected() == 1)
                })
            })
            .await
    }

    /// Starts a new series of tries for an event of this API key.
    pub async fn redeliver(
        &self,
        api_key_id: &str,
        event_id: &str,
    ) -> Result<Option<Event>, StoreError> {
        let ids = (api_key_id.to_owned(), event_id.to_owned());
        let event = self
            .writer
            .run(ids, |(api_key_id, event_id), connection| {
                Box::pin(async move {
                    // A try that is under way keeps its lease.
                    sqlx::query(AssertSqlSafe(format!(
                        "UPDATE events SET status = 'pending', tries = 0, \
                         due_at = CASE WHEN lease_token IS NULL THEN $1 ELSE due_at END \
                         WHERE id = $2 AND EXISTS (SELECT 1 FROM uploads \
                         WHERE id = events.upload_id AND api_key_id = $3) RETURNING {COLUMNS}"
                    )))
                    .bind(Timestamp::now().as_millisecond())
                    .bind(event_id)
                    .bind(api_key_id)
                    .fetch_optional(connection)
                    .await?
                    .as_ref()
                    .map(event_from_row)
                    .transpose()
                })
            })
            .await?;
        self.deliveries_wanted.notify_waiters();
        Ok(event)
    }
}

/// The events inherit the trace of their upload.
pub async fn insert_events(
    connection: &mut SqliteConnection,
    upload_id: &str,
    events: &[NewEvent],
) -> sqlx::Result<()> {
    let now = Timestamp::now().as_millisecond();
    for event in events {
        sqlx::query(
            "INSERT INTO events (id, upload_id, type, payload, traceparent, status, tries, \
             due_at, created_at) \
             SELECT $1, id, $2, $3, traceparent, 'pending', 0, $4, $4 \
             FROM uploads WHERE id = $5",
        )
        .bind(&event.id)
        .bind(event.kind.as_str())
        .bind(&event.payload)
        .bind(now)
        .bind(upload_id)
        .execute(&mut *connection)
        .await?;
    }
    Ok(())
}

pub async fn events_of(
    connection: &mut SqliteConnection,
    upload_id: &str,
) -> sqlx::Result<Vec<Event>> {
    sqlx::query(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM events WHERE upload_id = $1 ORDER BY id"
    )))
    .bind(upload_id)
    .fetch_all(connection)
    .await?
    .iter()
    .map(event_from_row)
    .collect()
}

fn event_from_row(row: &SqliteRow) -> sqlx::Result<Event> {
    Ok(Event {
        id: row.try_get("id")?,
        kind: row.try_get("type")?,
        status: decode(row, "status")?,
        tries: row.try_get("tries")?,
        last_error: row.try_get("last_error")?,
        created_at: timestamp(row, "created_at")?,
    })
}

fn delivery_from_row(row: &SqliteRow) -> sqlx::Result<Delivery> {
    Ok(Delivery {
        event_id: row.try_get("id")?,
        payload: row.try_get("payload")?,
        traceparent: row.try_get("traceparent")?,
        tries: row.try_get("tries")?,
    })
}
