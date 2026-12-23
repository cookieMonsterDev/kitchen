//! Leases on the rows of a work queue. See "Database" in `docs/decisions.md`.

use std::time::Duration;

use jiff::Timestamp;
use sqlx::AssertSqlSafe;

use super::{Store, StoreError};

#[derive(Clone, Copy, Debug)]
pub enum Queue {
    Checks,
    Deliveries,
}

impl Queue {
    fn table(self) -> &'static str {
        match self {
            Self::Checks => "uploads",
            Self::Deliveries => "events",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Lease {
    pub queue: Queue,
    pub id: String,
    pub token: String,
}

/// Work together with the lease on it.
#[derive(Clone, Debug)]
pub struct Leased<T> {
    pub lease: Lease,
    pub item: T,
}

impl Store {
    /// Moves the end of a lease. Returns `false` when the lease was lost.
    pub async fn renew_lease(&self, lease: &Lease, duration: Duration) -> Result<bool, StoreError> {
        self.set_due(lease, "lease_token", Timestamp::now() + duration)
            .await
    }

    /// Gives the work back, for any node to take at once.
    pub async fn release_lease(&self, lease: &Lease) -> Result<bool, StoreError> {
        self.set_due(lease, "NULL", Timestamp::now()).await
    }

    async fn set_due(
        &self,
        lease: &Lease,
        new_token: &'static str,
        due_at: Timestamp,
    ) -> Result<bool, StoreError> {
        self.writer
            .run(lease.clone(), move |lease, connection| {
                Box::pin(async move {
                    let table = lease.queue.table();
                    let updated = sqlx::query(AssertSqlSafe(format!(
                        "UPDATE {table} SET due_at = $1, lease_token = {new_token} \
                         WHERE id = $2 AND lease_token = $3"
                    )))
                    .bind(due_at.as_millisecond())
                    .bind(&lease.id)
                    .bind(&lease.token)
                    .execute(connection)
                    .await?;
                    Ok(updated.rows_affected() == 1)
                })
            })
            .await
    }
}
