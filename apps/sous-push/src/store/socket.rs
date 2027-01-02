//! Persistence for live direct WebSocket connections (`socket_connections`) and claiming
//! `device_offline` waiting deliveries when a device connects or on PostgreSQL cross-node polls.

use sqlx::{AnyConnection, any::AnyRow};

use super::{
    DueWait, Queue, Store, StoreError,
    engine::Engine,
    row,
    rows::{DeliveryId, Rows},
    sql::{self, Sql},
    take::read_wait,
    unreadable::Unreadable,
};
use crate::{
    model::{AppName, Lane, NodeId},
    telemetry::CommitKind,
};

/// `$1`: app, `$2`: user_id, `$3`: device_id, `$4`: node.
const UPSERT_CONNECTION: Sql = Sql::same(
    "
        INSERT INTO socket_connections (app, user_id, device_id, node)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (app, user_id, device_id) DO UPDATE SET node = excluded.node",
);

/// `$1`: app, `$2`: user_id, `$3`: device_id, `$4`: node. Checks `node = $4` so closing an older
/// connection never removes a row that another node has already replaced.
const DELETE_CONNECTION: Sql = Sql::same(
    "
        DELETE FROM socket_connections
        WHERE app = $1 AND user_id = $2 AND device_id = $3 AND node = $4",
);

/// `$1`: node. Removes all connection rows owned by a node on clean shutdown or takeover.
pub(super) const DELETE_NODE_CONNECTIONS: Sql =
    Sql::same("DELETE FROM socket_connections WHERE node = $1");

/// Claims up to `$5` `device_offline` waiting deliveries for one device `(app, user_id, device_id)`
/// when it connects to `$1`. Uses `waiting_offline (user_id, device_id)`.
const TAKE_OFFLINE_FOR_DEVICE: Sql = Sql {
    sqlite: "
        UPDATE waiting SET lease = $1
        FROM (SELECT w.message_id AS m, w.user_id AS u, w.device_id AS d
            FROM waiting w
            WHERE w.user_id = $3 AND w.device_id = $4
                AND w.reason = 'device_offline' AND w.lease IS NULL
                AND EXISTS (SELECT 1 FROM open_messages o WHERE o.id = w.message_id AND o.app = $2)
            ORDER BY w.lane, w.message_id LIMIT $5) p
        WHERE message_id = p.m AND user_id = p.u AND device_id = p.d
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0)
        RETURNING lower(hex(message_id)), user_id, device_id, tries, story,
            (SELECT json_array(o.app, o.category, o.urgency, o.expires_at, o.content,
                lower(hex(o.replace_id)), o.traceparent, o.options, lower(hex(o.campaign_id)))
            FROM open_messages o WHERE o.id = waiting.message_id),
            provider, lane",
    postgres: "
        WITH p AS MATERIALIZED (
            SELECT w.message_id AS m, w.user_id AS u, w.device_id AS d
            FROM waiting w
            WHERE w.user_id = $3 AND w.device_id = $4
                AND w.reason = 'device_offline' AND w.lease IS NULL
                AND EXISTS (SELECT 1 FROM open_messages o WHERE o.id = w.message_id AND o.app = $2)
            ORDER BY w.lane, w.message_id LIMIT $5
            FOR UPDATE OF w SKIP LOCKED)
        UPDATE waiting SET lease = $1 FROM p
        WHERE message_id = ANY(ARRAY[p.m]) AND user_id = p.u AND device_id = p.d
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0 FOR KEY SHARE)
        RETURNING encode(message_id, 'hex'), user_id, device_id, tries, story,
            (SELECT json_build_array(o.app, o.category, o.urgency, o.expires_at, o.content,
                encode(o.replace_id, 'hex'), o.traceparent, o.options,
                encode(o.campaign_id, 'hex'))::text
            FROM open_messages o WHERE o.id = waiting.message_id),
            provider, lane",
};

/// Claims up to `$2` `device_offline` waiting deliveries left by other nodes for devices currently
/// connected to `$1` in `socket_connections`. Used only on PostgreSQL while this node has open
/// direct WebSockets.
const TAKE_OFFLINE_FOR_NODE: Sql = Sql {
    sqlite: "
        UPDATE waiting SET lease = $1
        FROM (SELECT w.message_id AS m, w.user_id AS u, w.device_id AS d
            FROM socket_connections sc
            CROSS JOIN waiting w ON w.user_id = sc.user_id AND w.device_id = sc.device_id
            WHERE sc.node = $1
                AND w.reason = 'device_offline' AND w.lease IS NULL
                AND EXISTS (SELECT 1 FROM open_messages o WHERE o.id = w.message_id AND o.app = sc.app)
            ORDER BY w.lane, w.message_id LIMIT $2) p
        WHERE message_id = p.m AND user_id = p.u AND device_id = p.d
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0)
        RETURNING lower(hex(message_id)), user_id, device_id, tries, story,
            (SELECT json_array(o.app, o.category, o.urgency, o.expires_at, o.content,
                lower(hex(o.replace_id)), o.traceparent, o.options, lower(hex(o.campaign_id)))
            FROM open_messages o WHERE o.id = waiting.message_id),
            provider, lane",
    postgres: "
        WITH sc AS MATERIALIZED (
            SELECT app, user_id, device_id FROM socket_connections WHERE node = $1),
        p AS MATERIALIZED (
            SELECT w.message_id AS m, w.user_id AS u, w.device_id AS d
            FROM sc
            JOIN waiting w ON w.user_id = ANY(ARRAY[sc.user_id]) AND w.device_id = sc.device_id
            WHERE w.reason = 'device_offline' AND w.lease IS NULL
                AND EXISTS (SELECT 1 FROM open_messages o WHERE o.id = w.message_id AND o.app = sc.app)
            ORDER BY w.lane, w.message_id LIMIT $2
            FOR UPDATE OF w SKIP LOCKED)
        UPDATE waiting SET lease = $1 FROM p
        WHERE message_id = ANY(ARRAY[p.m]) AND user_id = p.u AND device_id = p.d
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0 FOR KEY SHARE)
        RETURNING encode(message_id, 'hex'), user_id, device_id, tries, story,
            (SELECT json_build_array(o.app, o.category, o.urgency, o.expires_at, o.content,
                encode(o.replace_id, 'hex'), o.traceparent, o.options,
                encode(o.campaign_id, 'hex'))::text
            FROM open_messages o WHERE o.id = waiting.message_id),
            provider, lane",
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, UPSERT_CONNECTION),
    (super::sql::PlanKind::Batch, DELETE_CONNECTION),
    (super::sql::PlanKind::Batch, DELETE_NODE_CONNECTIONS),
    (super::sql::PlanKind::Batch, TAKE_OFFLINE_FOR_DEVICE),
    (super::sql::PlanKind::Batch, TAKE_OFFLINE_FOR_NODE),
];

impl Store {
    /// Records that `(app, user, device)` currently holds an open direct WebSocket on `node`.
    pub async fn register_socket(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
        node: NodeId,
    ) -> Result<(), StoreError> {
        let text = self.text(UPSERT_CONNECTION);
        let input = (
            app.clone(),
            Box::<str>::from(user),
            Box::<str>::from(device),
            node,
        );
        self.writer
            .run(
                Queue::Other,
                input,
                move |(app, user, device, node), connection| {
                    Box::pin(async move {
                        sqlx::query(text)
                            .bind(&**app)
                            .bind(&**user)
                            .bind(&**device)
                            .bind(*node)
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await
    }

    /// Removes the `socket_connections` row for `(app, user, device)` if it still belongs to
    /// `node`.
    pub async fn unregister_socket(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
        node: NodeId,
    ) -> Result<(), StoreError> {
        let text = self.text(DELETE_CONNECTION);
        let input = (
            app.clone(),
            Box::<str>::from(user),
            Box::<str>::from(device),
            node,
        );
        self.writer
            .run(
                Queue::Other,
                input,
                move |(app, user, device, node), connection| {
                    Box::pin(async move {
                        sqlx::query(text)
                            .bind(&**app)
                            .bind(&**user)
                            .bind(&**device)
                            .bind(*node)
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await
    }

    /// Removes all `socket_connections` rows owned by `node` (called on shutdown).
    pub async fn clear_node_sockets(&self, node: NodeId) -> Result<u64, StoreError> {
        let text = self.text(DELETE_NODE_CONNECTIONS);
        self.writer
            .run(Queue::Other, node, move |node, connection| {
                Box::pin(async move {
                    let result = sqlx::query(text).bind(*node).execute(connection).await?;
                    Ok(result.rows_affected())
                })
            })
            .await
    }

    /// Claims up to `limit` `device_offline` waiting deliveries for `(app, user, device)` under
    /// `node`'s lease.
    pub async fn take_offline_for_device(
        &self,
        node: NodeId,
        app: &AppName,
        user: &str,
        device: &str,
        limit: u32,
    ) -> Result<Vec<DueWait>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let engine = self.engine;
        let text = self.text(TAKE_OFFLINE_FOR_DEVICE);
        let input = (
            node,
            app.clone(),
            Box::<str>::from(user),
            Box::<str>::from(device),
            i64::from(limit),
        );
        self.writer
            .run_as(
                Queue::Other,
                CommitKind::Take,
                Vec::len,
                |_| {},
                input,
                move |(node, app, user, device, limit), connection| {
                    Box::pin(async move {
                        let rows = sqlx::query(text)
                            .bind(*node)
                            .bind(&**app)
                            .bind(&**user)
                            .bind(&**device)
                            .bind(*limit)
                            .fetch_all(&mut *connection)
                            .await?;
                        parse_offline_waits(connection, engine, *node, rows).await
                    })
                },
            )
            .await
    }

    /// Claims up to `limit` `device_offline` waiting deliveries for devices connected to `node`.
    /// Called only on PostgreSQL while `node` has open direct WebSockets.
    pub async fn take_offline_for_node(
        &self,
        node: NodeId,
        limit: u32,
    ) -> Result<Vec<DueWait>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let engine = self.engine;
        let text = self.text(TAKE_OFFLINE_FOR_NODE);
        let input = (node, i64::from(limit));
        self.writer
            .run_as(
                Queue::Other,
                CommitKind::Take,
                Vec::len,
                |_| {},
                input,
                move |(node, limit), connection| {
                    Box::pin(async move {
                        let rows = sqlx::query(text)
                            .bind(*node)
                            .bind(*limit)
                            .fetch_all(&mut *connection)
                            .await?;
                        parse_offline_waits(connection, engine, *node, rows).await
                    })
                },
            )
            .await
    }
}

async fn parse_offline_waits(
    connection: &mut AnyConnection,
    engine: Engine,
    node: NodeId,
    rows: Vec<AnyRow>,
) -> sqlx::Result<Vec<DueWait>> {
    let mut waits = Vec::with_capacity(rows.len());
    let mut orphans: Vec<DeliveryId> = Vec::new();
    let mut unreadable = Unreadable::new();
    for row in &rows {
        let id = (
            row::message_id(row, 0)?,
            row::text(row, 1)?,
            row::text(row, 2)?,
        );
        let lane = row::number::<Lane>(row, 7).unwrap_or(Lane::Direct);
        match row::read(|| read_wait(row, &id, lane)) {
            Ok(Some(wait)) => waits.push(wait),
            Ok(None) => orphans.push(id),
            Err(error) => unreadable.add_wait(row, id, &error),
        }
    }
    let _ = unreadable.put_off(connection, engine, node).await?;
    if !orphans.is_empty() {
        sqlx::query(sql::END_WAITS.text(engine))
            .bind(Rows::of_waits(&orphans).text().to_owned())
            .bind(node)
            .fetch_all(connection)
            .await?;
    }
    Ok(waits)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        model::{ProviderKind, now},
        reason::Reason,
        store::{NewMessage, NewWait, Partial, Results, testing::TestDatabase},
        story::Story,
        testing::{APP, message, user_device},
    };

    #[tokio::test]
    async fn registers_replaces_and_cleans_up_socket_connections() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = AppName::from(APP);
        let node1 = store.lease().node();
        let node2 = node1.wrapping_add(1);

        store
            .register_socket(&app, "ann", "linux-1", node1)
            .await
            .unwrap();
        // A second node taking over the same device replaces the node column.
        store
            .register_socket(&app, "ann", "linux-1", node2)
            .await
            .unwrap();
        // Unregistering with the stale node ID must NOT delete node2's row.
        store
            .unregister_socket(&app, "ann", "linux-1", node1)
            .await
            .unwrap();
        // Clearing node2's rows removes it.
        assert_eq!(store.clear_node_sockets(node2).await.unwrap(), 1);
        assert_eq!(store.clear_node_sockets(node2).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn claims_device_offline_waits_for_device_and_node() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = AppName::from(APP);
        let node = store.lease().node();

        let msg1 = Arc::new(message([user_device("ann", "linux-1")]));
        let msg2 = Arc::new(message([user_device("bob", "linux-2")]));
        store
            .accept_now(
                vec![
                    NewMessage {
                        message: Arc::clone(&msg1),
                        waits_for: None,
                    },
                    NewMessage {
                        message: Arc::clone(&msg2),
                        waits_for: None,
                    },
                ],
                None,
            )
            .await
            .unwrap();

        let far_future = now() + 3_600_000;
        let results = Arc::new(Results {
            partial: vec![
                Partial {
                    message: Arc::clone(&msg1),
                    deliveries: Vec::new(),
                    were_waiting: false,
                    gives_up_lease: true,
                },
                Partial {
                    message: Arc::clone(&msg2),
                    deliveries: Vec::new(),
                    were_waiting: false,
                    gives_up_lease: true,
                },
            ],
            waits: vec![
                NewWait {
                    message: Arc::clone(&msg1),
                    user: "ann".into(),
                    device: "linux-1".into(),
                    provider: Some(ProviderKind::Socket),
                    due_at: far_future,
                    reason: Reason::DeviceOffline,
                    tries: 0,
                    story: Story::default(),
                    was_waiting: false,
                },
                NewWait {
                    message: Arc::clone(&msg2),
                    user: "bob".into(),
                    device: "linux-2".into(),
                    provider: Some(ProviderKind::Socket),
                    due_at: far_future,
                    reason: Reason::DeviceOffline,
                    tries: 0,
                    story: Story::default(),
                    was_waiting: false,
                },
            ],
            ..Results::default()
        });
        store.record(node, results).await.unwrap();

        // Device-specific claim takes only ann's waiting delivery.
        let ann_waits = store
            .take_offline_for_device(node, &app, "ann", "linux-1", 10)
            .await
            .unwrap();
        assert_eq!(ann_waits.len(), 1);
        assert_eq!(ann_waits[0].message.id, msg1.id);
        assert_eq!(ann_waits[0].provider, Some(ProviderKind::Socket));

        // Register bob's device in socket_connections and claim via node join.
        store
            .register_socket(&app, "bob", "linux-2", node)
            .await
            .unwrap();
        let node_waits = store.take_offline_for_node(node, 10).await.unwrap();
        assert_eq!(node_waits.len(), 1);
        assert_eq!(node_waits[0].message.id, msg2.id);

        // Second claim finds nothing left.
        assert!(
            store
                .take_offline_for_node(node, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
