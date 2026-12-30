//! Topic subscription persistence (Phase 2A).

use std::collections::BTreeSet;

use sqlx::Row;

use super::{Queue, Store, StoreError, row, rows::Rows, sql::Sql};
use crate::model::{AppName, Millis, now};

/// One topic subscription of a user (`device` is `None` when subscribed as a whole user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionRecord {
    pub topic: Box<str>,
    pub device: Option<Box<str>>,
    pub created_at: Millis,
}

/// Counts of rows inserted and removed by a batch subscription update.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionCounts {
    pub added: u64,
    pub removed: u64,
}

/// `$1`: `[[app, topic, user_id, device_id], ...]`, `$2`: `created_at`.
pub(super) const ADD_SUBSCRIPTIONS: Sql = Sql {
    sqlite: "
        INSERT INTO subscriptions (app, topic, user_id, device_id, created_at)
        SELECT value->>0, value->>1, value->>2, value->>3, $2
        FROM jsonb_each($1) WHERE true
        ON CONFLICT (app, topic, user_id, device_id) DO NOTHING",
    postgres: "
        INSERT INTO subscriptions (app, topic, user_id, device_id, created_at)
        SELECT v->>0, v->>1, v->>2, v->>3, $2::bigint
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT (app, topic, user_id, device_id) DO NOTHING",
};

/// `$1`: `[[app, topic, user_id, device_id], ...]`.
pub(super) const REMOVE_SUBSCRIPTIONS: Sql = Sql {
    sqlite: "
        DELETE FROM subscriptions
        WHERE (app, topic, user_id, device_id) IN (
            SELECT value->>0, value->>1, value->>2, value->>3 FROM jsonb_each($1))",
    postgres: "
        DELETE FROM subscriptions USING jsonb_array_elements($1::jsonb) r(v)
        WHERE app = ANY(ARRAY[r.v->>0]) AND topic = r.v->>1
            AND user_id = r.v->>2 AND device_id = r.v->>3",
};

/// `$1`: app, `$2`: topic, `$3`: user_id. Deletes both user-level and device-level subscriptions
/// of the user for this topic.
pub(super) const DELETE_USER_TOPIC: Sql = Sql::same(
    "
        DELETE FROM subscriptions
        WHERE app = $1 AND topic = $2 AND user_id = $3",
);

/// `$1`: app, `$2`: user_id.
pub(super) const LIST_USER_TOPICS: Sql = Sql::same(
    "
        SELECT topic, device_id, created_at
        FROM subscriptions
        WHERE app = $1 AND user_id = $2
        ORDER BY topic, device_id",
);

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, ADD_SUBSCRIPTIONS),
    (super::sql::PlanKind::Batch, REMOVE_SUBSCRIPTIONS),
    (super::sql::PlanKind::Batch, DELETE_USER_TOPIC),
    (super::sql::PlanKind::Reader, LIST_USER_TOPICS),
];

impl Store {
    /// Adds and removes subscriptions for one topic in a single transaction using single-statement
    /// JSON batch SQL. Each entry is `(user_id, device_id)` where an empty `device_id` means all
    /// devices of the user.
    pub async fn change_subscriptions(
        &self,
        app: &AppName,
        topic: &str,
        add: &[(Box<str>, Box<str>)],
        remove: &[(Box<str>, Box<str>)],
    ) -> Result<SubscriptionCounts, StoreError> {
        let add_set: BTreeSet<(&str, &str)> = add.iter().map(|(u, d)| (&**u, &**d)).collect();
        let remove_set: BTreeSet<(&str, &str)> = remove.iter().map(|(u, d)| (&**u, &**d)).collect();
        if add_set.is_empty() && remove_set.is_empty() {
            return Ok(SubscriptionCounts::default());
        }
        let add_rows = Rows::of(
            add_set
                .iter()
                .map(|(user, device)| (&**app, topic, *user, *device)),
        );
        let remove_rows = Rows::of(
            remove_set
                .iter()
                .map(|(user, device)| (&**app, topic, *user, *device)),
        );
        let add_sql = self.text(ADD_SUBSCRIPTIONS);
        let remove_sql = self.text(REMOVE_SUBSCRIPTIONS);
        let at = now();
        let input = (add_rows, remove_rows, at);
        self.writer
            .run(
                Queue::Other,
                input,
                move |(add_rows, remove_rows, at), connection| {
                    Box::pin(async move {
                        let added = if add_rows.is_empty() {
                            0
                        } else {
                            sqlx::query(add_sql)
                                .bind(add_rows.text())
                                .bind(*at)
                                .execute(&mut *connection)
                                .await?
                                .rows_affected()
                        };
                        let removed = if remove_rows.is_empty() {
                            0
                        } else {
                            sqlx::query(remove_sql)
                                .bind(remove_rows.text())
                                .execute(&mut *connection)
                                .await?
                                .rows_affected()
                        };
                        Ok(SubscriptionCounts { added, removed })
                    })
                },
            )
            .await
    }

    /// Subscribes a single user (when `device` is `None`) or one device to `topic`.
    pub async fn subscribe(
        &self,
        app: &AppName,
        topic: &str,
        user: &str,
        device: Option<&str>,
    ) -> Result<(), StoreError> {
        let entry = [(Box::from(user), Box::from(device.unwrap_or_default()))];
        self.change_subscriptions(app, topic, &entry, &[]).await?;
        Ok(())
    }

    /// Unsubscribes a single user-level (`device: None`) or device-level subscription from `topic`.
    pub async fn unsubscribe_device(
        &self,
        app: &AppName,
        topic: &str,
        user: &str,
        device: Option<&str>,
    ) -> Result<(), StoreError> {
        let entry = [(Box::from(user), Box::from(device.unwrap_or_default()))];
        self.change_subscriptions(app, topic, &[], &entry).await?;
        Ok(())
    }

    /// Removes all subscriptions (user-level and device-level) of `user` for `topic`.
    pub async fn unsubscribe_user(
        &self,
        app: &AppName,
        topic: &str,
        user: &str,
    ) -> Result<(), StoreError> {
        let sql = self.text(DELETE_USER_TOPIC);
        let input = (app.clone(), Box::<str>::from(topic), Box::<str>::from(user));
        self.writer
            .run(
                Queue::Other,
                input,
                move |(app, topic, user), connection| {
                    Box::pin(async move {
                        sqlx::query(sql)
                            .bind(&**app)
                            .bind(&**topic)
                            .bind(&**user)
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await
    }

    /// Lists all topic subscriptions of a user, sorted by `(topic, device_id)`.
    pub async fn user_topics(
        &self,
        app: &AppName,
        user: &str,
    ) -> Result<Vec<SubscriptionRecord>, StoreError> {
        let query = sqlx::query(self.text(LIST_USER_TOPICS))
            .bind(&**app)
            .bind(user);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            rows.iter()
                .map(|item| {
                    let topic = row::text(item, 0)?;
                    let device = row::text(item, 1)?;
                    let created_at: Millis = item.try_get(2)?;
                    Ok(SubscriptionRecord {
                        topic,
                        device: (!device.is_empty()).then_some(device),
                        created_at,
                    })
                })
                .collect()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::TestDatabase;

    #[tokio::test]
    async fn batch_subscribes_unsubscribes_and_lists_user_topics() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app: AppName = "shop".into();

        let add = vec![
            ("ann".into(), "".into()),
            ("ann".into(), "phone".into()),
            ("bob".into(), "".into()),
        ];
        let counts = store
            .change_subscriptions(&app, "news", &add, &[])
            .await
            .unwrap();
        assert_eq!(
            counts,
            SubscriptionCounts {
                added: 3,
                removed: 0
            }
        );

        // Repeating the same add is idempotent and inserts 0 new rows.
        let again = store
            .change_subscriptions(&app, "news", &add, &[])
            .await
            .unwrap();
        assert_eq!(again, SubscriptionCounts::default());

        store.subscribe(&app, "alerts", "ann", None).await.unwrap();

        let topics = store.user_topics(&app, "ann").await.unwrap();
        let summary: Vec<_> = topics
            .iter()
            .map(|row| (&*row.topic, row.device.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [("alerts", None), ("news", None), ("news", Some("phone"))]
        );

        // Removing device-level subscription keeps user-level subscription.
        store
            .unsubscribe_device(&app, "news", "ann", Some("phone"))
            .await
            .unwrap();
        let topics = store.user_topics(&app, "ann").await.unwrap();
        let summary: Vec<_> = topics
            .iter()
            .map(|row| (&*row.topic, row.device.as_deref()))
            .collect();
        assert_eq!(summary, [("alerts", None), ("news", None)]);

        // Removing user from topic clears both user-level and device-level rows.
        store
            .subscribe(&app, "news", "ann", Some("tablet"))
            .await
            .unwrap();
        store.unsubscribe_user(&app, "news", "ann").await.unwrap();
        let topics = store.user_topics(&app, "ann").await.unwrap();
        assert_eq!(topics.len(), 1);
        assert_eq!(&*topics[0].topic, "alerts");

        // Batch remove reports exact removed count.
        let removed = store
            .change_subscriptions(
                &app,
                "news",
                &[],
                &[("bob".into(), "".into()), ("missing".into(), "".into())],
            )
            .await
            .unwrap();
        assert_eq!(
            removed,
            SubscriptionCounts {
                added: 0,
                removed: 1
            }
        );
    }
}
