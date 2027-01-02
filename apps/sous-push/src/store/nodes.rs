//! The row of this node, and the rows of nodes that stopped without leaving.

use std::{sync::Arc, time::Duration};

use serde_json::value::RawValue;
use sqlx::{AnyConnection, Row};
use tokio::time::sleep;
use tracing::{error, warn};

use super::{
    Lease, Queue, Store, StoreError,
    lease::Moment,
    row,
    rows::{MAX_ROWS, Rows},
    sql::{self, Sql},
    take::Release,
    writer::Writer,
};
use crate::{
    model::{Millis, NodeId, millis, now},
    reason::Reason,
    shutdown::Shutdown,
};

/// How long after the end of its lease a node counts as dead. The clocks of nodes can differ by some
/// of it.
pub const GRACE: Duration = Duration::from_secs(5);

/// From this difference to the clock of the server, there is a warning.
const NOTABLE_DIFFERENCE: Duration = Duration::from_secs(2);

/// From this one, two nodes can differ by [`GRACE`], so this node must not work.
const MAX_DIFFERENCE: Duration = Duration::from_millis(2500);

/// Pause before the next try when a renewal failed.
const RENEWAL_PAUSE: Duration = Duration::from_secs(1);

/// Pause between two tries to release unclaimed rows.
const RELEASE_PAUSE: Duration = Duration::from_secs(2);

/// Rows of a table that are read at once, to find those of a node.
const PAGE: i64 = 5000;

/// Adds the row of a new node, before it accepts anything.
pub(super) async fn join(writer: &Writer, duration: Duration) -> Result<Lease, StoreError> {
    let asked = Moment::now();
    let node = add_node(writer, duration).await?;
    Ok(Lease::new(node, duration, asked))
}

async fn add_node(writer: &Writer, duration: Duration) -> Result<NodeId, StoreError> {
    let node: NodeId = fastrand::i64(1..);
    let until = now() + millis(duration);
    let insert = writer.run(Queue::Lease, (node, until), |(node, until), connection| {
        Box::pin(async move {
            sqlx::query("INSERT INTO nodes (id, lease_until) VALUES ($1, $2)")
                .bind(*node)
                .bind(*until)
                .execute(connection)
                .await?;
            Ok(())
        })
    });
    insert.await?;
    Ok(node)
}

/// What a renewal tells.
struct Renewed {
    other_nodes: u32,
    /// Between the clocks of this node and of PostgreSQL. Above 0, the one of this node is behind.
    difference: Option<Millis>,
}

impl Store {
    /// Renews the lease until `shutdown.abort`, also while the node stops. When it is lost, the node
    /// gets another number.
    pub async fn keep_lease(&self, shutdown: Shutdown) {
        let keep = async { tokio::join!(self.renew_lease(), self.settle_unclaimed()) };
        shutdown.abort.run_until_cancelled(keep).await;
    }

    async fn renew_lease(&self) {
        loop {
            sleep(self.lease.duration() / 3).await;
            while let Err(error) = self.renew().await {
                warn!(%error, "cannot renew the lease of this node");
                sleep(RENEWAL_PAUSE.min(self.lease.duration() / 10)).await;
            }
        }
    }

    pub(super) async fn renew(&self) -> Result<(), StoreError> {
        let (node, duration) = (self.lease.node(), self.lease.duration());
        let text = self.text(sql::RENEW);
        let asked = Moment::now();
        let renew = self
            .writer
            .run(Queue::Lease, node, move |node, connection| {
                Box::pin(renew(connection, text, *node, duration))
            });
        let Some(renewed) = renew.await? else {
            let asked = Moment::now();
            let node = add_node(&self.writer, duration).await?;
            error!("this node lost its lease, so other nodes send its messages");
            self.metrics.lease_lost();
            self.lease.replaced(node, asked);
            return Ok(());
        };
        self.lease.renewed(asked, renewed.other_nodes + 1);
        if let Some(difference) = renewed.difference {
            self.lease.set_clock_difference(difference);
            self.metrics.clock_difference(difference as f64 / 1000.0);
            if difference.abs() >= millis(NOTABLE_DIFFERENCE) {
                warn!(
                    milliseconds = difference,
                    "the clocks of this node and of the database differ"
                );
            }
        }
        Ok(())
    }

    /// Fails when the clock of this node is so wrong that other nodes could take its messages.
    pub(super) fn check_clock(&self) -> Result<(), StoreError> {
        let difference = self.lease.clock_difference();
        if difference.abs() > millis(MAX_DIFFERENCE) {
            return Err(StoreError::Clock(difference));
        }
        Ok(())
    }

    async fn settle_unclaimed(&self) {
        loop {
            self.unclaimed.added().await;
            if let Err(error) = self.release_unclaimed().await {
                warn!(%error, "cannot release messages whose request got no answer");
            }
            sleep(RELEASE_PAUSE).await;
        }
    }

    /// Releases the rows of nodes whose lease ended more than [`GRACE`] ago, and returns their number.
    pub async fn take_over(&self) -> Result<u64, StoreError> {
        // One that was retired has 0, also when the takeover was interrupted.
        let ended_before = now() - millis(GRACE);
        let own = self.lease.node();
        let query = sqlx::query("SELECT id FROM nodes WHERE lease_until < $1 AND id <> $2")
            .bind(ended_before)
            .bind(own);
        let nodes = self.read(async |connection| query.fetch_all(connection).await);
        let nodes = nodes.await?;
        let mut count = 0;
        for node in &nodes {
            let node = row::number(node, 0)?;
            if !self.retire(node, ended_before).await? {
                continue;
            }
            let released = self.release_node(node, Reason::NodeStopped).await?;
            warn!(
                rows = released,
                "released the work of a node that stopped or lost the database"
            );
            count += released;
        }
        Ok(count)
    }

    /// Deletes the row of this node, after everything that it held was given back.
    pub async fn leave(&self) -> Result<(), StoreError> {
        // If this is interrupted, another node goes on without a wait for the end of the lease.
        let node = self.lease.node();
        if self.retire(node, Millis::MAX).await? {
            self.release_node(node, Reason::ServerRestarted).await?;
        }
        Ok(())
    }

    /// Ends the lease of a node, unless it ends later than this. From then on, nothing new gets it.
    async fn retire(&self, node: NodeId, ended_before: Millis) -> Result<bool, StoreError> {
        let text = self.text(sql::RETIRE);
        let input = (node, ended_before);
        let retire = self
            .writer
            .run(Queue::Lease, input, move |(node, before), connection| {
                let query = sqlx::query(text).bind(*node).bind(*before);
                Box::pin(async move { Ok(query.execute(connection).await?.rows_affected()) })
            });
        Ok(retire.await? > 0)
    }

    /// Releases everything that names a retired node, and deletes its row.
    async fn release_node(&self, node: NodeId, reason: Reason) -> Result<u64, StoreError> {
        let release = |sql| Release::new(self.engine, sql, node, reason);
        // Events come last: a transaction that stores some has the lease of messages.
        let messages = (sql::FIND_LEASED_MESSAGES, "", release(sql::RELEASE));
        let waits = (
            sql::FIND_LEASED_WAITS,
            r#"["","",""]"#,
            release(sql::RELEASE_WAITS),
        );
        let events = Release::of_events(self.engine, node);
        let events = (sql::FIND_LEASED_EVENTS, "", events);
        let mut count = 0;
        for (find, first, release) in [messages, waits, events] {
            count += self.release_rows(find, first, release).await?;
        }
        let release_chores = self.text(sql::RELEASE_CHORES);
        let delete_sockets = self.text(super::socket::DELETE_NODE_CONNECTIONS);
        let end = self
            .writer
            .run(Queue::Other, node, move |node, connection| {
                Box::pin(async move {
                    let release = sqlx::query(release_chores).bind(*node).bind(now());
                    let count = release.execute(&mut *connection).await?.rows_affected();
                    sqlx::query(delete_sockets)
                        .bind(*node)
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query("DELETE FROM nodes WHERE id = $1 AND lease_until = 0")
                        .bind(*node)
                        .execute(connection)
                        .await?;
                    Ok(count)
                })
            });
        Ok(count + end.await?)
    }

    /// Reads a table in pages, from the ID `last`, and releases the rows with the lease.
    async fn release_rows(
        &self,
        find: Sql,
        last: &str,
        release: Release,
    ) -> Result<u64, StoreError> {
        let release = Arc::new(release);
        let mut last: Box<str> = last.into();
        let mut count = 0;
        loop {
            let query = sqlx::query(self.text(find))
                .bind(&*last)
                .bind(PAGE)
                .bind(release.lease());
            let page = self.read(async |connection| query.fetch_one(connection).await);
            let page = page.await?;
            let Some(next) = row::optional_text(&page, 0)? else {
                return Ok(count);
            };
            last = next;
            let ids: Vec<&RawValue> = row::json(&page, 1)?;
            for ids in ids.chunks(MAX_ROWS) {
                let input = (Arc::clone(&release), Rows::of(ids));
                let write = self
                    .writer
                    .run(Queue::Other, input, |(release, ids), connection| {
                        Box::pin(release.run(connection, ids, false))
                    });
                count += write.await?;
            }
        }
    }
}

async fn renew(
    connection: &mut AnyConnection,
    text: &'static str,
    node: NodeId,
    duration: Duration,
) -> sqlx::Result<Option<Renewed>> {
    let asked = now();
    let query = sqlx::query(text)
        .bind(asked + millis(duration))
        .bind(node)
        .bind(asked);
    let Some(row) = query.fetch_optional(connection).await? else {
        return Ok(None);
    };
    let server_time: Option<Millis> = row.try_get(1)?;
    // The server read its clock at some time between the question and the answer.
    let half = (now() - asked).max(0) / 2;
    Ok(Some(Renewed {
        other_nodes: row::number(&row, 0)?,
        difference: server_time.map(|time| time - asked - half),
    }))
}
