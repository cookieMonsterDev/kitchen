//! What is stored about users: their preferences, whether they are online, and what they have read.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use serde::Deserialize;
use sqlx::Row;
use tracing::error;

use super::{Queue, Store, StoreError, row, rows::Rows, sql::Sql};
use crate::{
    clears::Clears,
    model::{AppName, Lane, Millis, millis},
};

/// Stored per-user facts from the `users` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserRow {
    pub app: AppName,
    pub user: Box<str>,
    /// Category -> `(is_on, changed_at)`.
    pub preferences: BTreeMap<Box<str>, (bool, Millis)>,
    pub online: Option<bool>,
    pub status_at: Option<Millis>,
    pub online_until: Option<Millis>,
    /// Pending clears `(replace_id, read_at)` to attach to notifications for 24 h.
    pub clears: Clears,
}

/// `$1`: `[[app, user_id], ...]`. Returns one JSON text:
/// `[[position in $1, preferences, online, status_at, online_until, clears], ...]`.
pub(super) const LOAD_USERS: Sql = Sql {
    sqlite: "
        SELECT json_group_array(json_array(r.key, u.preferences, u.online, u.status_at,
            u.online_until, u.clears))
        FROM jsonb_each($1) r
        CROSS JOIN users u ON u.app = r.value->>0 AND u.user_id = r.value->>1",
    postgres: "
        SELECT json_agg(json_build_array(r.i - 1, u.preferences, u.online, u.status_at,
            u.online_until, u.clears))::text
        FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY r(v, i)
        JOIN users u ON u.app = ANY(ARRAY[r.v->>0]) AND u.user_id = r.v->>1",
};

/// `$1`: app, `$2`: user_id. Reads one user row.
pub(super) const GET_USER: Sql = Sql::same(
    "
        SELECT preferences, online, status_at, online_until, clears
        FROM users WHERE app = $1 AND user_id = $2",
);

/// `$1`: app, `$2`: user_id. Locks the user row while merging preference updates.
pub(super) const LOCK_USER_PREFS: Sql = Sql {
    sqlite: "SELECT preferences FROM users WHERE app = $1 AND user_id = $2",
    postgres: "SELECT preferences FROM users WHERE app = $1 AND user_id = $2 FOR UPDATE",
};

/// `$1`: app, `$2`: user_id, `$3`: preferences JSON text.
pub(super) const UPSERT_USER_PREFS: Sql = Sql::same(
    "
        INSERT INTO users (app, user_id, preferences) VALUES ($1, $2, $3)
        ON CONFLICT (app, user_id) DO UPDATE SET preferences = excluded.preferences",
);

/// No status counts longer than this. An event that comes later than this means nothing any more, so then
/// the time of the last status can be forgotten too.
pub const STATUS_LIFE: Duration = Duration::from_hours(24);

/// `$1`: `[[app, user_id, online, status_at, online_until, old_at], ...]` with each user once. A status
/// that is not newer than the stored one changes nothing.
macro_rules! report_status {
    ($greatest:literal, $select:literal) => {
        concat!(
            "
        INSERT INTO users (app, user_id, online, status_at, online_until, old_at)",
            $select,
            "
        ON CONFLICT (app, user_id) DO UPDATE SET online = excluded.online,
            status_at = excluded.status_at, online_until = excluded.online_until,
            old_at = ",
            $greatest,
            "(coalesce(users.old_at, 0), excluded.old_at)
        WHERE users.status_at IS NULL OR users.status_at < excluded.status_at"
        )
    };
}

pub(super) const REPORT_STATUS: Sql = Sql {
    sqlite: report_status!(
        "max",
        "
        SELECT value->>0, value->>1, value->>2, value->>3, value->>4, value->>5
        FROM jsonb_each($1) WHERE true"
    ),
    postgres: report_status!(
        "greatest",
        "
        SELECT v->>0, v->>1, (v->>2)::smallint, (v->>3)::bigint, (v->>4)::bigint, (v->>5)::bigint
        FROM jsonb_array_elements($1::jsonb) t(v)"
    ),
};

/// Whether a user is online, as somebody said at this time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub is_online: bool,
    pub at: Millis,
    /// Afterwards nobody knows, and the user counts as offline. At most [`STATUS_LIFE`] later.
    pub holds_until: Millis,
}

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, LOAD_USERS),
    (super::sql::PlanKind::Reader, GET_USER),
    (super::sql::PlanKind::Batch, LOCK_USER_PREFS),
    (super::sql::PlanKind::Batch, UPSERT_USER_PREFS),
    (super::sql::PlanKind::Batch, REPORT_STATUS),
];

#[derive(Deserialize)]
struct LoadedUser<'a> {
    position: usize,
    #[serde(borrow)]
    preferences: Option<Cow<'a, str>>,
    online: Option<i64>,
    status_at: Option<Millis>,
    online_until: Option<Millis>,
    #[serde(borrow)]
    clears: Option<Cow<'a, str>>,
}

fn parse_preferences(app: &AppName, text: Option<&str>) -> BTreeMap<Box<str>, (bool, Millis)> {
    text.map(|text| {
        serde_json::from_str::<BTreeMap<Box<str>, (u8, Millis)>>(text).unwrap_or_else(|error| {
            error!(%app, %error, "cannot read stored user preferences");
            BTreeMap::new()
        })
    })
    .unwrap_or_default()
    .into_iter()
    .map(|(category, (flag, at))| (category, (flag != 0, at)))
    .collect()
}

fn format_preferences(preferences: &BTreeMap<Box<str>, (bool, Millis)>) -> String {
    let encoded: BTreeMap<&str, (u8, Millis)> = preferences
        .iter()
        .map(|(category, &(is_on, at))| (&**category, (u8::from(is_on), at)))
        .collect();
    serde_json::to_string(&encoded).expect("preferences serialize to JSON")
}

pub(super) fn format_clears(clears: &Clears) -> String {
    serde_json::to_string(clears).expect("IDs and numbers serialize to JSON")
}

pub(super) fn parse_clears(app: &AppName, text: Option<&str>) -> Clears {
    text.map(|text| {
        serde_json::from_str::<Clears>(text).unwrap_or_else(|error| {
            error!(%app, %error, "cannot read stored user clears");
            Vec::new()
        })
    })
    .unwrap_or_default()
}

impl LoadedUser<'_> {
    fn into_row(self, app: &AppName, user: &str) -> UserRow {
        UserRow {
            app: app.clone(),
            user: user.into(),
            preferences: parse_preferences(app, self.preferences.as_deref()),
            online: self.online.map(|value| value != 0),
            status_at: self.status_at,
            online_until: self.online_until,
            clears: parse_clears(app, self.clears.as_deref()),
        }
    }
}

/// User rows keyed by `(app, user_id)`.
pub type LoadedUsers = HashMap<(AppName, Box<str>), UserRow>;

impl Store {
    /// Reads rows of `users` for a batch of `(app, user)` pairs in a single JSON query.
    pub async fn load_users(
        &self,
        lane: Lane,
        asked: &[(&AppName, &str)],
    ) -> Result<LoadedUsers, StoreError> {
        if asked.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = Rows::of(asked.iter().map(|(app, user)| (&***app, *user)));
        let query = sqlx::query(self.text(LOAD_USERS)).bind(rows.text());
        let answer = self
            .read_batch(lane, "users", asked.len(), async |connection| {
                query.fetch_one(connection).await
            })
            .await?;
        let loaded =
            row::list::<LoadedUser<'_>>(&answer, 0).map_err(|error| self.engine.failure(error))?;
        let mut map = HashMap::with_capacity(loaded.len());
        for item in loaded {
            if let Some(&(app, user)) = asked.get(item.position) {
                let row = item.into_row(app, user);
                map.insert((app.clone(), Box::from(user)), row);
            }
        }
        Ok(map)
    }

    /// Reads one user row from `users`, or `None` when nothing has been stored for that user.
    pub async fn user(&self, app: &AppName, user: &str) -> Result<Option<UserRow>, StoreError> {
        let query = sqlx::query(self.text(GET_USER)).bind(&**app).bind(user);
        let found = self
            .read(async |connection| query.fetch_optional(connection).await)
            .await?;
        let Some(found) = found else {
            return Ok(None);
        };
        let preferences: Option<String> = found.try_get(0).map_err(|e| self.engine.failure(e))?;
        let online: Option<i64> = found.try_get(1).map_err(|e| self.engine.failure(e))?;
        let status_at: Option<Millis> = found.try_get(2).map_err(|e| self.engine.failure(e))?;
        let online_until: Option<Millis> = found.try_get(3).map_err(|e| self.engine.failure(e))?;
        let clears: Option<String> = found.try_get(4).map_err(|e| self.engine.failure(e))?;
        Ok(Some(UserRow {
            app: app.clone(),
            user: user.into(),
            preferences: parse_preferences(app, preferences.as_deref()),
            online: online.map(|value| value != 0),
            status_at,
            online_until,
            clears: parse_clears(app, clears.as_deref()),
        }))
    }

    /// Stores the status of users, unless something newer is known.
    pub async fn report_status(
        &self,
        app: &AppName,
        users: &BTreeMap<&str, Status>,
    ) -> Result<(), StoreError> {
        if users.is_empty() {
            return Ok(());
        }
        // Sorted, so that two nodes never wait for each other.
        let rows = Rows::of(users.iter().map(|(user, status)| {
            let is_online = u8::from(status.is_online);
            let old_at = status.at + millis(STATUS_LIFE);
            (
                &**app,
                user,
                is_online,
                status.at,
                status.holds_until,
                old_at,
            )
        }));
        let text = self.text(REPORT_STATUS);
        let report = self
            .writer
            .run(Queue::Other, Arc::new(rows), move |rows, connection| {
                Box::pin(async move {
                    let report = sqlx::query(text).bind(rows.text());
                    report.execute(connection).await.map(|_| ())
                })
            });
        report.await
    }

    /// Merges category preference updates into `users.preferences` with timestamp `now`, preserving
    /// unchanged categories and their earlier timestamps.
    pub async fn update_preferences(
        &self,
        app: &AppName,
        user: &str,
        updates: &BTreeMap<Box<str>, bool>,
        now: Millis,
    ) -> Result<BTreeMap<Box<str>, (bool, Millis)>, StoreError> {
        if updates.is_empty() {
            return Ok(self
                .user(app, user)
                .await?
                .map(|row| row.preferences)
                .unwrap_or_default());
        }
        let engine = self.engine;
        let input = (app.clone(), Box::<str>::from(user), updates.clone(), now);
        self.writer
            .run(
                Queue::Other,
                input,
                move |(app, user, updates, now), connection| {
                    Box::pin(async move {
                        let existing = sqlx::query(LOCK_USER_PREFS.text(engine))
                            .bind(&**app)
                            .bind(&**user)
                            .fetch_optional(&mut *connection)
                            .await?;
                        let stored_text: Option<String> = match existing {
                            Some(row) => row.try_get(0)?,
                            None => None,
                        };
                        let mut prefs = parse_preferences(app, stored_text.as_deref());
                        for (category, &is_on) in updates {
                            prefs.insert(category.clone(), (is_on, *now));
                        }
                        let json = format_preferences(&prefs);
                        sqlx::query(UPSERT_USER_PREFS.text(engine))
                            .bind(&**app)
                            .bind(&**user)
                            .bind(&json)
                            .execute(&mut *connection)
                            .await?;
                        Ok(prefs)
                    })
                },
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::testing::TestDatabase, testing::APP};

    #[tokio::test]
    async fn updates_merges_and_loads_user_preferences_with_timestamps() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = AppName::from(APP);

        assert_eq!(store.user(&app, "ann").await.unwrap(), None);

        let t1 = 1_798_538_400_000;
        let first = BTreeMap::from([("news".into(), false), ("orders".into(), true)]);
        let saved = store
            .update_preferences(&app, "ann", &first, t1)
            .await
            .unwrap();
        assert_eq!(
            saved,
            BTreeMap::from([("news".into(), (false, t1)), ("orders".into(), (true, t1))])
        );

        // Updating only `news` preserves `orders` and its earlier timestamp `t1`.
        let t2 = t1 + 60_000;
        let second = BTreeMap::from([("news".into(), true)]);
        let updated = store
            .update_preferences(&app, "ann", &second, t2)
            .await
            .unwrap();
        assert_eq!(
            updated,
            BTreeMap::from([("news".into(), (true, t2)), ("orders".into(), (true, t1))])
        );

        // Batch `load_users` returns the exact same preferences and ignores unknown users.
        let loaded = store
            .load_users(Lane::Direct, &[(&app, "ann"), (&app, "nobody")])
            .await
            .unwrap();
        assert_eq!(loaded.len(), 1);
        let row = &loaded[&(app.clone(), Box::from("ann"))];
        assert_eq!(row.preferences, updated);

        // A new status changes no preference.
        let status = Status {
            is_online: true,
            at: t2,
            holds_until: t2 + 60_000,
        };
        let online = BTreeMap::from([("ann", status)]);
        store.report_status(&app, &online).await.unwrap();

        // Empty update does not mutate timestamps.
        let unchanged = store
            .update_preferences(&app, "ann", &BTreeMap::new(), t2 + 10_000)
            .await
            .unwrap();
        assert_eq!(unchanged, updated);
    }

    #[tokio::test]
    async fn the_newest_status_counts_whichever_comes_last() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app = AppName::from(APP);
        const AT: Millis = 1_798_538_400_000;
        for (is_online, at, expected) in [
            (true, AT, (true, AT)),
            // Late, and the same again.
            (false, AT - 1, (true, AT)),
            (false, AT, (true, AT)),
            (false, AT + 1, (false, AT + 1)),
            (true, AT, (false, AT + 1)),
        ] {
            let status = Status {
                is_online,
                at,
                holds_until: at + 1_000,
            };
            let users = BTreeMap::from([("ann", status), ("bob", status)]);
            store.report_status(&app, &users).await.unwrap();
            for user in ["ann", "bob"] {
                let row = store.user(&app, user).await.unwrap().unwrap();
                assert_eq!(
                    (row.online, row.status_at),
                    (Some(expected.0), Some(expected.1))
                );
                assert_eq!(row.online_until, Some(expected.1 + 1_000));
            }
        }
    }
}
