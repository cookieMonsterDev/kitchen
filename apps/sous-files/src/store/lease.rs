//! Leases on the rows of a work queue. See "Database" in the design decisions.

use std::time::Duration;

use jiff::Timestamp;
use sqlx::AssertSqlSafe;

use super::{Store, StoreError};

#[derive(Clone, Copy, Debug)]
pub enum Queue {
    Checks,
    Jobs,
    Deliveries,
    Deletions,
    Pruning,
}

impl Queue {
    fn table(self) -> &'static str {
        match self {
            Self::Checks => "uploads",
            Self::Jobs => "jobs",
            Self::Deliveries => "events",
            Self::Deletions => "deletions",
            Self::Pruning => "pruning",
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
        self.set_due(lease, Timestamp::now() + duration, "").await
    }

    /// Gives the work back, for any node to take at once. The attempt of a job then does not
    /// count.
    pub async fn release_lease(&self, lease: &Lease) -> Result<bool, StoreError> {
        let changes = match lease.queue {
            Queue::Jobs => ", lease_token = NULL, attempts = attempts - 1",
            Queue::Checks | Queue::Deliveries | Queue::Deletions | Queue::Pruning => {
                ", lease_token = NULL"
            }
        };
        self.set_due(lease, Timestamp::now(), changes).await
    }

    pub(super) async fn set_due(
        &self,
        lease: &Lease,
        due_at: Timestamp,
        other_changes: &'static str,
    ) -> Result<bool, StoreError> {
        self.writer
            .run(lease.clone(), move |lease, connection| {
                Box::pin(async move {
                    let table = lease.queue.table();
                    let updated = sqlx::query(AssertSqlSafe(format!(
                        "UPDATE {table} SET due_at = $1{other_changes} \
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
