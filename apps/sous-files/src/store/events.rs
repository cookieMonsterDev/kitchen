use std::time::Duration;

use jiff::Timestamp;
use sqlx::{AnyConnection, AssertSqlSafe, Row, any::AnyRow};
use uuid::Uuid;

use super::{
    Lease, Leased, Queue, Store, StoreError, Worker,
    row::{decode, number, timestamp},
    value_rows,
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
                    .bind(i64::from(limit))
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
                         tries = CASE WHEN tries = 0 THEN 1 ELSE tries END, due_at = NULL, lease_token = NULL \
                         WHERE id = $1 AND lease_token = $2",
                    )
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
        let tries: Option<i64> = self
            .writer
            .run(input, move |(lease, error), connection| {
                Box::pin(async move {
                    // `tries` is 0 when a redelivery was requested during this try. Its new
                    // series then starts at once.
                    sqlx::query_scalar(
                        "UPDATE events SET last_error = $1, lease_token = NULL, \
                         status = CASE WHEN tries = 0 THEN 'pending' ELSE $2 END, \
                         due_at = CASE WHEN tries = 0 THEN $3 ELSE $4 END \
                         WHERE id = $5 AND lease_token = $6 RETURNING tries",
                    )
                    .bind(error)
                    .bind(status.as_str())
                    .bind(Timestamp::now().as_millisecond())
                    .bind(next_try_at.map(Timestamp::as_millisecond))
                    .bind(&lease.id)
                    .bind(&lease.token)
                    .fetch_optional(connection)
                    .await
                })
            })
            .await?;
        if tries == Some(0) {
            self.wake(&Worker::Deliveries);
        }
        Ok(tries.is_some())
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
        if event.is_some() {
            self.wake(&Worker::Deliveries);
        }
        Ok(event)
    }
}

/// The events inherit the trace of their upload.
pub async fn insert_events(
    connection: &mut AnyConnection,
    upload_id: &str,
    events: &[NewEvent],
) -> sqlx::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let query = format!(
        "INSERT INTO events (id, upload_id, type, payload, traceparent, status, tries, \
         due_at, created_at) \
         SELECT event.column1, uploads.id, event.column2, event.column3, uploads.traceparent, \
             'pending', 0, $1, $1 \
         FROM uploads, (VALUES {}) AS event WHERE uploads.id = $2",
        value_rows(3, events.len(), 3)
    );
    let mut query = sqlx::query(AssertSqlSafe(query))
        .bind(Timestamp::now().as_millisecond())
        .bind(upload_id);
    for event in events {
        query = query
            .bind(&event.id)
            .bind(event.kind.as_str())
            .bind(&event.payload);
    }
    query.execute(connection).await?;
    Ok(())
}

pub async fn events_of(
    connection: &mut AnyConnection,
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

fn event_from_row(row: &AnyRow) -> sqlx::Result<Event> {
    Ok(Event {
        id: row.try_get("id")?,
        kind: row.try_get("type")?,
        status: decode(row, "status")?,
        tries: number(row, "tries")?,
        last_error: row.try_get("last_error")?,
        created_at: timestamp(row, "created_at")?,
    })
}

fn delivery_from_row(row: &AnyRow) -> sqlx::Result<Delivery> {
    Ok(Delivery {
        event_id: row.try_get("id")?,
        payload: row.try_get("payload")?,
        traceparent: row.try_get("traceparent")?,
        tries: number(row, "tries")?,
    })
}
