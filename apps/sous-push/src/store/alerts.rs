use sqlx::{
    Any, AnyConnection, Row,
    any::{AnyArguments, AnyRow},
    query::Query,
};
use tracing::error;

use super::{Queue, Store, StoreError, engine::Engine, events::insert_events, row, sql::Sql};
use crate::{
    model::{AppName, Millis, ProviderKind, now},
    providers::TargetKey,
    reason::{Reason, StoredReason},
    webhooks::{AlertEvent, EventBuilder, batches},
};

/// A problem of a target, or its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    pub target: TargetKey,
    pub reason: Reason,
    /// The cases since the last call.
    pub count: u32,
    pub at: Millis,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertRecord {
    pub provider: ProviderKind,
    pub scope: Box<str>,
    pub reason: StoredReason,
    pub since: Millis,
    pub last_at: Millis,
    pub count: u64,
}

/// Begins an alert, or adds the cases to it. `$1` to `$4`: app, provider, scope and reason, `$5`: now,
/// `$6`: the cases.
pub(super) const BEGIN_ALERT: Sql = Sql::same(
    "
        INSERT INTO provider_alerts (app, provider, scope, reason, since, last_at, count)
        VALUES ($1, $2, $3, $4, $5, $5, $6)
        ON CONFLICT (app, provider, scope, reason)
        DO UPDATE SET last_at = excluded.last_at, count = provider_alerts.count + excluded.count
        RETURNING count",
);

macro_rules! end_alerts {
    ($condition:literal) => {
        Sql::same(concat!(
            "
        DELETE FROM provider_alerts WHERE ",
            $condition,
            " RETURNING app, provider, scope, reason, since, last_at, count"
        ))
    };
}

/// The first four parameters of [`BEGIN_ALERT`].
pub(super) const END_ALERT: Sql =
    end_alerts!("app = $1 AND provider = $2 AND scope = $3 AND reason = $4");

/// `$1`: the time since which they had no new case.
pub(super) const END_SILENT_ALERTS: Sql = end_alerts!("last_at < $1");

pub(super) const ALERTS: Sql = Sql::same(
    "
        SELECT app, provider, scope, reason, since, last_at, count FROM provider_alerts
        WHERE app = $1 ORDER BY provider, scope, reason",
);

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, BEGIN_ALERT),
    (super::sql::PlanKind::Batch, END_ALERT),
    (super::sql::PlanKind::Reader, ALERTS),
    (super::sql::PlanKind::SmallTable, END_SILENT_ALERTS),
];

fn read_record(row: &AnyRow) -> sqlx::Result<AlertRecord> {
    let reason: &str = row.try_get(3)?;
    Ok(AlertRecord {
        provider: row::number(row, 1)?,
        scope: row::text(row, 2)?,
        reason: StoredReason::read(reason),
        since: row.try_get(4)?,
        last_at: row.try_get(5)?,
        count: row::number(row, 6)?,
    })
}

type AnyQuery<'q> = Query<'q, Any, AnyArguments>;

fn bind_key<'q>(query: AnyQuery<'q>, alert: &'q Alert) -> AnyQuery<'q> {
    let target = &alert.target;
    query
        .bind(&*target.app)
        .bind(target.provider.number())
        .bind(&*target.scope)
        .bind(alert.reason.code())
}

/// Runs a statement that deletes alerts, and stores the event `provider.recovered` of each. Those of a
/// newer version have none, because this one does not know their reason or their provider.
async fn end_alerts(
    connection: &mut AnyConnection,
    engine: Engine,
    delete: AnyQuery<'_>,
    events: &EventBuilder,
    at: Millis,
) -> sqlx::Result<u64> {
    let rows = delete.fetch_all(&mut *connection).await?;
    let mut recovered = Vec::new();
    for row in &rows {
        let app = row.try_get(0)?;
        let record = match read_record(row) {
            Ok(record) => record,
            Err(error) => {
                error!(app, %error, "cannot read an alert that ends, so it has no event");
                continue;
            }
        };
        let StoredReason::Known(reason) = record.reason else {
            continue;
        };
        recovered.extend(events.recovered(&AlertEvent {
            app,
            provider: record.provider,
            scope: &record.scope,
            reason,
            count: record.count,
            since: record.since,
            at,
        }));
    }
    insert_events(connection, engine, &batches(recovered, at), None, at).await?;
    Ok(rows.len() as u64)
}

impl Store {
    /// Adds the cases to the alert, or begins one with the event `provider.alert`. Returns whether it
    /// is new.
    pub async fn alert(&self, alert: Alert) -> Result<bool, StoreError> {
        let (engine, begin) = (self.engine, self.text(BEGIN_ALERT));
        let input = (alert, self.events.clone());
        let store = self
            .writer
            .run(Queue::Other, input, move |(alert, events), connection| {
                Box::pin(async move {
                    let query = bind_key(sqlx::query(begin), alert).bind(alert.at);
                    let query = query.bind(i64::from(alert.count));
                    let row = query.fetch_one(&mut *connection).await?;
                    let is_new = row::number::<i64>(&row, 0)? <= i64::from(alert.count);
                    if !is_new {
                        return Ok(false);
                    }
                    let event = events.alert(&AlertEvent {
                        app: &alert.target.app,
                        provider: alert.target.provider,
                        scope: &alert.target.scope,
                        reason: alert.reason,
                        count: alert.count.into(),
                        since: alert.at,
                        at: alert.at,
                    });
                    let event = batches(event.into_iter().collect(), alert.at);
                    insert_events(connection, engine, &event, None, alert.at).await?;
                    Ok(true)
                })
            });
        store.await
    }

    /// Ends the alert, if there is one, with the event `provider.recovered`.
    pub async fn recover(&self, alert: Alert) -> Result<bool, StoreError> {
        let (engine, end) = (self.engine, self.text(END_ALERT));
        let input = (alert, self.events.clone());
        let ended = self
            .writer
            .run(Queue::Other, input, move |(alert, events), connection| {
                let delete = bind_key(sqlx::query(end), alert);
                Box::pin(end_alerts(connection, engine, delete, events, alert.at))
            });
        Ok(ended.await? > 0)
    }

    /// Ends the alerts without a new case since this time, and returns their number. A node reports a
    /// problem that lasts again and again, so the one that reported these is gone.
    pub async fn end_silent_alerts(&self, silent_since: Millis) -> Result<u64, StoreError> {
        let (engine, end) = (self.engine, self.text(END_SILENT_ALERTS));
        let input = (silent_since, self.events.clone());
        let ended = self.writer.run(
            Queue::Other,
            input,
            move |(silent_since, events), connection| {
                let delete = sqlx::query(end).bind(*silent_since);
                Box::pin(end_alerts(connection, engine, delete, events, now()))
            },
        );
        ended.await
    }

    pub async fn alerts(&self, app: &AppName) -> Result<Vec<AlertRecord>, StoreError> {
        let query = sqlx::query(self.text(ALERTS)).bind(&**app);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            let alerts = rows.iter().filter_map(|row| {
                let skip =
                    |error| error!(%app, %error, "cannot read an alert, so it is not listed");
                read_record(row).map_err(skip).ok()
            });
            Ok(alerts.collect())
        })
        .await
    }
}
