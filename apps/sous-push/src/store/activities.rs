//! Live Activity tokens and broadcast channels persistence (Phase 3C).

use std::borrow::Cow;

use serde::Deserialize;
use sqlx::{Row, any::AnyRow};
use tracing::error;

use super::{Queue, Store, StoreError, row, rows::Rows, sql::Sql};
use crate::{
    message::Environment,
    model::{AppName, Lane, Millis, now},
};

/// A Live Activity start/update token or broadcast channel loaded on the sending path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityToken {
    pub app: AppName,
    /// Empty string for a broadcast channel.
    pub user: Box<str>,
    /// Device ID for a device token, or channel name for a broadcast channel.
    pub device: Box<str>,
    pub kind: Box<str>,
    /// Empty string for activity start tokens; activity or channel name otherwise.
    pub name: Box<str>,
    /// Hex push token for devices, or base64 Apple `channel_id` for broadcast channels.
    pub token: Box<str>,
    pub expires_at: Millis,
    /// Set for broadcast channels, `None` for device tokens.
    pub environment: Option<Environment>,
    /// Set for broadcast channels (`0` = no storage, `1` = keep latest), `None` for device tokens.
    pub stores: Option<u8>,
}

/// Lookup key for loading Live Activity tokens (or channels when `user` is empty) on the sending
/// path.
#[derive(Clone, Copy, Debug)]
pub struct AskedActivity<'a> {
    pub app: &'a AppName,
    pub user: &'a str,
    pub device: Option<&'a str>,
    pub kind: &'a str,
    pub name: &'a str,
}

/// A dead Live Activity token reported by APNs (`410`). Removing it deletes only the matching row
/// in `activities` and never touches `devices`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoneActivityToken {
    pub app: AppName,
    pub user: Box<str>,
    pub device: Box<str>,
    pub kind: Box<str>,
    pub name: Box<str>,
    pub token: Box<str>,
}

/// A device registered to receive updates/ends for a named Live Activity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityDevice {
    pub user: Box<str>,
    pub device: Box<str>,
    pub kind: Box<str>,
}

/// A stored Apple Live Activity broadcast channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityChannel {
    pub name: Box<str>,
    pub environment: Environment,
    pub channel_id: Box<str>,
    pub stores: u8,
    pub created_at: Millis,
}

fn env_to_i64(env: Environment) -> i64 {
    match env {
        Environment::Production => 0,
        Environment::Sandbox => 1,
    }
}

fn env_from_i64(value: i64) -> Option<Environment> {
    match value {
        0 => Some(Environment::Production),
        1 => Some(Environment::Sandbox),
        _ => None,
    }
}

pub(super) const UPSERT_ACTIVITY: Sql = Sql::same(
    "
        INSERT INTO activities (app, user_id, device_id, kind, name, token, expires_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT (app, user_id, device_id, kind, name)
        DO UPDATE SET token = excluded.token, expires_at = excluded.expires_at",
);

pub(super) const DELETE_ACTIVITY_BY_NAME: Sql = Sql::same(
    "
        DELETE FROM activities
        WHERE app = $1 AND user_id = $2 AND device_id = $3 AND name = $4 AND name <> ''",
);

/// `$1`: `[[app, user_id, device_id, kind, name, token], ...]`.
/// Deletes ONLY rows whose token still matches the dead token (never deleting a newer token and
/// never touching `devices`).
pub(super) const REMOVE_ACTIVITY_TOKENS: Sql = Sql {
    sqlite: "
        DELETE FROM activities
        WHERE (app, user_id, device_id, kind, name) IN (
            SELECT value->>0, value->>1, value->>2, value->>3, value->>4 FROM jsonb_each($1)
        ) AND EXISTS (
            SELECT 1 FROM jsonb_each($1) r
            WHERE r.value->>0 = activities.app AND r.value->>1 = activities.user_id
              AND r.value->>2 = activities.device_id AND r.value->>3 = activities.kind
              AND r.value->>4 = activities.name AND r.value->>5 = activities.token
        )",
    postgres: "
        DELETE FROM activities USING jsonb_array_elements($1::jsonb) r(v)
        WHERE app = ANY(ARRAY[r.v->>0]) AND user_id = r.v->>1 AND device_id = r.v->>2
            AND kind = r.v->>3 AND name = r.v->>4 AND token = r.v->>5",
};

/// `$1`: `[[app, user_id, device_id_or_null, kind, name], ...]`, `$2`: now (Millis).
/// Returns one JSON text: `[[app, user_id, device_id, kind, name, token, expires_at], ...]`.
pub(super) const LOAD_ACTIVITIES: Sql = Sql {
    sqlite: "
        SELECT json_group_array(json_array(a.app, a.user_id, a.device_id, a.kind, a.name,
            a.token, a.expires_at))
        FROM jsonb_each($1) r
        CROSS JOIN activities a ON a.app = r.value->>0 AND a.user_id = r.value->>1
        WHERE (r.value->>2 IS NULL OR a.device_id = r.value->>2)
            AND (r.value->>3 = '' OR a.kind = r.value->>3)
            AND a.name = r.value->>4
            AND a.expires_at > $2",
    postgres: "
        SELECT json_agg(json_build_array(a.app, a.user_id, a.device_id, a.kind, a.name,
            a.token, a.expires_at))::text
        FROM jsonb_array_elements($1::jsonb) r(v)
        JOIN activities a ON a.app = ANY(ARRAY[r.v->>0]) AND a.user_id = r.v->>1
        WHERE (r.v->>2 IS NULL OR a.device_id = r.v->>2)
            AND (r.v->>3 = '' OR a.kind = r.v->>3)
            AND a.name = r.v->>4
            AND a.expires_at > $2",
};

/// `$1`: `[[app, channel_name], ...]`.
/// Returns one JSON text: `[[app, name, environment, channel_id, stores, created_at], ...]`.
pub(super) const LOAD_ACTIVITY_CHANNELS: Sql = Sql {
    sqlite: "
        SELECT json_group_array(json_array(c.app, c.name, c.environment, c.channel_id, c.stores,
            c.created_at))
        FROM jsonb_each($1) r
        CROSS JOIN activity_channels c ON c.app = r.value->>0 AND c.name = r.value->>1",
    postgres: "
        SELECT json_agg(json_build_array(c.app, c.name, c.environment, c.channel_id, c.stores,
            c.created_at))::text
        FROM jsonb_array_elements($1::jsonb) r(v)
        JOIN activity_channels c ON c.app = ANY(ARRAY[r.v->>0]) AND c.name = r.v->>1",
};

pub(super) const ACTIVITIES_BY_NAME: Sql = Sql::same(
    "
        SELECT user_id, device_id, kind FROM activities
        WHERE app = $1 AND name = $2 AND name <> '' AND expires_at > $3
        ORDER BY user_id, device_id
        LIMIT $4",
);

pub(super) const LIST_CHANNELS: Sql = Sql::same(
    "
        SELECT name, environment, channel_id, stores, created_at FROM activity_channels
        WHERE app = $1 ORDER BY name, environment",
);

pub(super) const CHANNELS_BY_NAME: Sql = Sql::same(
    "
        SELECT name, environment, channel_id, stores, created_at FROM activity_channels
        WHERE app = $1 AND name = $2 ORDER BY environment",
);

pub(super) const GET_CHANNEL: Sql = Sql::same(
    "
        SELECT name, environment, channel_id, stores, created_at FROM activity_channels
        WHERE app = $1 AND name = $2 AND environment = $3",
);

pub(super) const INSERT_CHANNEL: Sql = Sql::same(
    "
        INSERT INTO activity_channels (app, name, environment, channel_id, stores, created_at)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (app, name, environment) DO NOTHING",
);

pub(super) const DELETE_CHANNEL: Sql = Sql::same(
    "
        DELETE FROM activity_channels WHERE app = $1 AND name = $2 AND environment = $3",
);

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, UPSERT_ACTIVITY),
    (super::sql::PlanKind::Batch, DELETE_ACTIVITY_BY_NAME),
    (super::sql::PlanKind::Batch, REMOVE_ACTIVITY_TOKENS),
    (super::sql::PlanKind::Batch, LOAD_ACTIVITIES),
    (super::sql::PlanKind::Batch, LOAD_ACTIVITY_CHANNELS),
    (super::sql::PlanKind::Batch, INSERT_CHANNEL),
    (super::sql::PlanKind::Batch, DELETE_CHANNEL),
    (super::sql::PlanKind::Reader, ACTIVITIES_BY_NAME),
    (super::sql::PlanKind::Reader, LIST_CHANNELS),
    (super::sql::PlanKind::Reader, CHANNELS_BY_NAME),
    (super::sql::PlanKind::Reader, GET_CHANNEL),
];

#[derive(Deserialize)]
struct LoadedActivity<'a> {
    #[serde(borrow)]
    app: Cow<'a, str>,
    #[serde(borrow)]
    user: Cow<'a, str>,
    #[serde(borrow)]
    device: Cow<'a, str>,
    #[serde(borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    token: Cow<'a, str>,
    expires_at: Millis,
}

#[derive(Deserialize)]
struct LoadedChannel<'a> {
    #[serde(borrow)]
    app: Cow<'a, str>,
    #[serde(borrow)]
    name: Cow<'a, str>,
    environment: i64,
    #[serde(borrow)]
    channel_id: Cow<'a, str>,
    stores: i64,
    created_at: Millis,
}

fn read_channel(row: &AnyRow) -> sqlx::Result<ActivityChannel> {
    let env_num: i64 = row.try_get(1)?;
    let environment = env_from_i64(env_num).ok_or_else(|| sqlx::Error::ColumnDecode {
        index: "1".to_owned(),
        source: "unknown APNs environment".into(),
    })?;
    let stores: i64 = row.try_get(3)?;
    Ok(ActivityChannel {
        name: row::text(row, 0)?,
        environment,
        channel_id: row::text(row, 2)?,
        stores: u8::try_from(stores).unwrap_or(0),
        created_at: row.try_get(4)?,
    })
}

impl Store {
    /// Stores or updates a Live Activity start token (`name = ""`) or per-activity update token.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_activity_token(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
        kind: &str,
        name: &str,
        token: &str,
        expires_at: Millis,
    ) -> Result<(), StoreError> {
        let sql = self.text(UPSERT_ACTIVITY);
        let input = (
            app.clone(),
            Box::<str>::from(user),
            Box::<str>::from(device),
            Box::<str>::from(kind),
            Box::<str>::from(name),
            Box::<str>::from(token),
            expires_at,
        );
        self.writer
            .run(Queue::Other, input, move |input, connection| {
                let (app, user, device, kind, name, token, expires_at) = input;
                Box::pin(async move {
                    sqlx::query(sql)
                        .bind(&**app)
                        .bind(&**user)
                        .bind(&**device)
                        .bind(&**kind)
                        .bind(&**name)
                        .bind(&**token)
                        .bind(*expires_at)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .await
    }

    /// Deletes a device's update token(s) for a named Live Activity.
    pub async fn delete_activity_token(
        &self,
        app: &AppName,
        user: &str,
        device: &str,
        name: &str,
    ) -> Result<(), StoreError> {
        let sql = self.text(DELETE_ACTIVITY_BY_NAME);
        let input = (
            app.clone(),
            Box::<str>::from(user),
            Box::<str>::from(device),
            Box::<str>::from(name),
        );
        self.writer
            .run(
                Queue::Other,
                input,
                move |(app, user, device, name), conn| {
                    Box::pin(async move {
                        sqlx::query(sql)
                            .bind(&**app)
                            .bind(&**user)
                            .bind(&**device)
                            .bind(&**name)
                            .execute(conn)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await
    }

    /// Deletes dead Live Activity token rows reported by APNs (`410`). Never deletes devices.
    pub async fn remove_activity_tokens(
        &self,
        tokens: Vec<GoneActivityToken>,
    ) -> Result<(), StoreError> {
        if tokens.is_empty() {
            return Ok(());
        }
        let sql = self.text(REMOVE_ACTIVITY_TOKENS);
        let remove = async |part: std::sync::Arc<[GoneActivityToken]>| {
            let rows = Rows::of(part.iter().map(|item| {
                (
                    &*item.app,
                    &*item.user,
                    &*item.device,
                    &*item.kind,
                    &*item.name,
                    &*item.token,
                )
            }));
            self.writer
                .run(Queue::Other, rows.text().to_owned(), move |json, conn| {
                    Box::pin(async move {
                        sqlx::query(sql).bind(json).execute(conn).await?;
                        Ok(())
                    })
                })
                .await?;
            Ok(vec![(); part.len()])
        };
        let skip = |item: &GoneActivityToken, error: &StoreError| {
            error!(app = %item.app, %error, "cannot delete dead Live Activity token");
        };
        let _ = self.write_in_parts(tokens, remove, skip).await?;
        Ok(())
    }

    /// Reads Live Activity tokens (and broadcast channels when `user` is empty) for a batch of
    /// recipients in at most one JSON query per table.
    pub async fn load_activities(
        &self,
        lane: Lane,
        asked: &[AskedActivity<'_>],
    ) -> Result<Vec<ActivityToken>, StoreError> {
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let mut device_asks = Vec::new();
        let mut channel_asks = Vec::new();
        for item in asked {
            if item.user.is_empty() {
                channel_asks.push((&**item.app, item.name));
            } else {
                device_asks.push((&**item.app, item.user, item.device, item.kind, item.name));
            }
        }
        let mut tokens = Vec::new();
        if !device_asks.is_empty() {
            let rows = Rows::of(device_asks.iter());
            let current = now();
            let query = sqlx::query(self.text(LOAD_ACTIVITIES))
                .bind(rows.text())
                .bind(current);
            let answer = self
                .read_batch(lane, "activities", device_asks.len(), async |connection| {
                    query.fetch_one(connection).await
                })
                .await?;
            let loaded = row::list::<LoadedActivity<'_>>(&answer, 0)
                .map_err(|error| self.engine.failure(error))?;
            tokens.extend(loaded.into_iter().map(|item| ActivityToken {
                app: AppName::from(&*item.app),
                user: Box::from(&*item.user),
                device: Box::from(&*item.device),
                kind: Box::from(&*item.kind),
                name: Box::from(&*item.name),
                token: Box::from(&*item.token),
                expires_at: item.expires_at,
                environment: None,
                stores: None,
            }));
        }
        if !channel_asks.is_empty() {
            channel_asks.sort_unstable();
            channel_asks.dedup();
            let rows = Rows::of(channel_asks.iter());
            let query = sqlx::query(self.text(LOAD_ACTIVITY_CHANNELS)).bind(rows.text());
            let answer = self
                .read_batch(
                    lane,
                    "activity_channels",
                    channel_asks.len(),
                    async |connection| query.fetch_one(connection).await,
                )
                .await?;
            let loaded = row::list::<LoadedChannel<'_>>(&answer, 0)
                .map_err(|error| self.engine.failure(error))?;
            for item in loaded {
                let Some(environment) = env_from_i64(item.environment) else {
                    continue;
                };
                tokens.push(ActivityToken {
                    app: AppName::from(&*item.app),
                    user: "".into(),
                    device: Box::from(&*item.name),
                    kind: "".into(),
                    name: Box::from(&*item.name),
                    token: Box::from(&*item.channel_id),
                    expires_at: Millis::MAX,
                    environment: Some(environment),
                    stores: Some(u8::try_from(item.stores).unwrap_or(0)),
                });
            }
        }
        Ok(tokens)
    }

    /// Lists up to `limit` non-expired devices registered for a named Live Activity.
    pub async fn activity_devices_by_name(
        &self,
        app: &AppName,
        name: &str,
        current: Millis,
        limit: u32,
    ) -> Result<Vec<ActivityDevice>, StoreError> {
        let query = sqlx::query(self.text(ACTIVITIES_BY_NAME))
            .bind(&**app)
            .bind(name)
            .bind(current)
            .bind(i64::from(limit));
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            rows.iter()
                .map(|row| {
                    Ok(ActivityDevice {
                        user: row::text(row, 0)?,
                        device: row::text(row, 1)?,
                        kind: row::text(row, 2)?,
                    })
                })
                .collect()
        })
        .await
    }

    /// Lists all broadcast channels for an app.
    pub async fn list_activity_channels(
        &self,
        app: &AppName,
    ) -> Result<Vec<ActivityChannel>, StoreError> {
        let query = sqlx::query(self.text(LIST_CHANNELS)).bind(&**app);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            rows.iter().map(read_channel).collect()
        })
        .await
    }

    /// Finds broadcast channels for `(app, name)` across environments.
    pub async fn activity_channels_by_name(
        &self,
        app: &AppName,
        name: &str,
    ) -> Result<Vec<ActivityChannel>, StoreError> {
        let query = sqlx::query(self.text(CHANNELS_BY_NAME))
            .bind(&**app)
            .bind(name);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            rows.iter().map(read_channel).collect()
        })
        .await
    }

    /// Finds a single broadcast channel for `(app, name, environment)`.
    pub async fn get_activity_channel(
        &self,
        app: &AppName,
        name: &str,
        environment: Environment,
    ) -> Result<Option<ActivityChannel>, StoreError> {
        let query = sqlx::query(self.text(GET_CHANNEL))
            .bind(&**app)
            .bind(name)
            .bind(env_to_i64(environment));
        self.read(async |connection| {
            let row = query.fetch_optional(connection).await?;
            row.as_ref().map(read_channel).transpose()
        })
        .await
    }

    /// Inserts a broadcast channel. Returns `false` if `(app, name, environment)` already exists.
    pub async fn create_activity_channel(
        &self,
        app: &AppName,
        channel: &ActivityChannel,
    ) -> Result<bool, StoreError> {
        let sql = self.text(INSERT_CHANNEL);
        let input = (app.clone(), channel.clone());
        self.writer
            .run(Queue::Other, input, move |(app, channel), conn| {
                Box::pin(async move {
                    let result = sqlx::query(sql)
                        .bind(&**app)
                        .bind(&*channel.name)
                        .bind(env_to_i64(channel.environment))
                        .bind(&*channel.channel_id)
                        .bind(i64::from(channel.stores))
                        .bind(channel.created_at)
                        .execute(conn)
                        .await?;
                    Ok(result.rows_affected() == 1)
                })
            })
            .await
    }

    /// Deletes a broadcast channel for `(app, name, environment)`. Returns `true` if a row was
    /// removed.
    pub async fn delete_activity_channel(
        &self,
        app: &AppName,
        name: &str,
        environment: Environment,
    ) -> Result<bool, StoreError> {
        let sql = self.text(DELETE_CHANNEL);
        let input = (app.clone(), Box::<str>::from(name), env_to_i64(environment));
        self.writer
            .run(Queue::Other, input, move |(app, name, env), conn| {
                Box::pin(async move {
                    let result = sqlx::query(sql)
                        .bind(&**app)
                        .bind(&**name)
                        .bind(*env)
                        .execute(conn)
                        .await?;
                    Ok(result.rows_affected() == 1)
                })
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Platform,
        store::{Registration, testing::TestDatabase},
        testing::{APP, apns},
    };

    #[tokio::test]
    async fn stores_loads_and_deletes_activity_tokens_and_channels() {
        let db = TestDatabase::new();
        let store = db.open().await;
        let app = AppName::from(APP);
        let future = now() + 3_600_000;
        let expired = now() - 1_000;

        // Register a device first so we can prove dead-activity removal never removes the device.
        store
            .register(vec![Registration {
                app: app.clone(),
                user: "ann".into(),
                device: "phone".into(),
                platform: Platform::Ios,
                address: apns("0011223344"),
                language: None,
                time_zone: None,
                app_version: None,
                version_number: None,
                attributes: None,
                encryption: None,
                replaces: None,
                confirm_hash: None,
            }])
            .await
            .unwrap();

        // Store start token, active update token, and expired update token.
        store
            .put_activity_token(&app, "ann", "phone", "Delivery", "", "aa11", future)
            .await
            .unwrap();
        store
            .put_activity_token(&app, "ann", "phone", "Delivery", "order-1", "bb22", future)
            .await
            .unwrap();
        store
            .put_activity_token(&app, "ann", "phone", "Delivery", "old", "cc33", expired)
            .await
            .unwrap();

        // Batch load finds start token and non-expired update token, skipping expired.
        let loaded = store
            .load_activities(
                Lane::Direct,
                &[
                    AskedActivity {
                        app: &app,
                        user: "ann",
                        device: None,
                        kind: "Delivery",
                        name: "",
                    },
                    AskedActivity {
                        app: &app,
                        user: "ann",
                        device: Some("phone"),
                        kind: "",
                        name: "order-1",
                    },
                    AskedActivity {
                        app: &app,
                        user: "ann",
                        device: Some("phone"),
                        kind: "",
                        name: "old",
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(
            loaded
                .iter()
                .any(|t| t.name.is_empty() && &*t.token == "aa11")
        );
        assert!(
            loaded
                .iter()
                .any(|t| &*t.name == "order-1" && &*t.token == "bb22")
        );

        // Removing dead activity token deletes ONLY the activity row, NEVER the device!
        store
            .remove_activity_tokens(vec![GoneActivityToken {
                app: app.clone(),
                user: "ann".into(),
                device: "phone".into(),
                kind: "Delivery".into(),
                name: "order-1".into(),
                token: "bb22".into(),
            }])
            .await
            .unwrap();
        assert!(
            store
                .activity_devices_by_name(&app, "order-1", now(), 10)
                .await
                .unwrap()
                .is_empty()
        );
        let device = store.device(&app, "ann", "phone").await.unwrap().unwrap();
        assert!(device.removed.is_none(), "device must stay registered");

        // Start token is unaffected by deleting update token.
        let start = store
            .load_activities(
                Lane::Direct,
                &[AskedActivity {
                    app: &app,
                    user: "ann",
                    device: Some("phone"),
                    kind: "Delivery",
                    name: "",
                }],
            )
            .await
            .unwrap();
        assert_eq!(start.len(), 1);

        // Broadcast channel CRUD and batch load via empty user.
        let channel = ActivityChannel {
            name: "game-42".into(),
            environment: Environment::Production,
            channel_id: "Y2hhbm5lbC00Mg==".into(),
            stores: 0,
            created_at: now(),
        };
        assert!(store.create_activity_channel(&app, &channel).await.unwrap());
        assert!(!store.create_activity_channel(&app, &channel).await.unwrap());
        let loaded_channels = store
            .load_activities(
                Lane::Direct,
                &[AskedActivity {
                    app: &app,
                    user: "",
                    device: Some("game-42"),
                    kind: "",
                    name: "game-42",
                }],
            )
            .await
            .unwrap();
        assert_eq!(loaded_channels.len(), 1);
        assert_eq!(&*loaded_channels[0].token, "Y2hhbm5lbC00Mg==");
        assert_eq!(
            loaded_channels[0].environment,
            Some(Environment::Production)
        );
        assert_eq!(loaded_channels[0].stores, Some(0));

        assert!(
            store
                .delete_activity_channel(&app, "game-42", Environment::Production)
                .await
                .unwrap()
        );
        assert!(store.list_activity_channels(&app).await.unwrap().is_empty());
    }
}
