//! Per-user preferences, online status and pending clears persistence (S2, Phases 3D, 4B).

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

use serde::Deserialize;
use tracing::error;

use super::{Store, StoreError, row, rows::Rows, sql::Sql};
use crate::model::{AppName, Lane, Millis, ReplaceId};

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
    pub clears: Vec<(ReplaceId, Millis)>,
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

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] =
    &[(super::sql::PlanKind::Batch, LOAD_USERS)];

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

impl LoadedUser<'_> {
    fn into_row(self, app: &AppName, user: &str) -> UserRow {
        let preferences = self
            .preferences
            .as_deref()
            .map(|text| {
                serde_json::from_str::<BTreeMap<Box<str>, (u8, Millis)>>(text).unwrap_or_else(
                    |error| {
                        error!(%app, %error, "cannot read stored user preferences");
                        BTreeMap::new()
                    },
                )
            })
            .unwrap_or_default()
            .into_iter()
            .map(|(category, (flag, at))| (category, (flag != 0, at)))
            .collect();
        let clears = self
            .clears
            .as_deref()
            .map(|text| {
                serde_json::from_str::<Vec<(ReplaceId, Millis)>>(text).unwrap_or_else(|error| {
                    error!(%app, %error, "cannot read stored user clears");
                    Vec::new()
                })
            })
            .unwrap_or_default();
        UserRow {
            app: app.clone(),
            user: user.into(),
            preferences,
            online: self.online.map(|value| value != 0),
            status_at: self.status_at,
            online_until: self.online_until,
            clears,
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
}
