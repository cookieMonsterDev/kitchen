//! Audience paging (`Everyone`, `Topic`, `Filter`) and bounded audience preview counting.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::Row;

use super::{Store, StoreError, row, sql::Sql};
use crate::{
    audience::{Filter, FilterDevice, Zones},
    message::Recipient,
    model::{AppName, Millis, Platform, ProviderKind, now},
};

/// Maximum number of raw rows scanned per page.
pub const PAGE_SIZE: usize = 5_000;

/// Default wall-clock budget for [`Store::preview_audience`].
pub const PREVIEW_BUDGET: Duration = Duration::from_secs(5);

/// Who a campaign targets. Segments are resolved to their `Filter` when a campaign starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    Everyone,
    Topic(Box<str>),
    Filter(Box<Filter>),
}

/// Primary-key cursor `(user_id, device_id)` between pages of an audience scan.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub user: Box<str>,
    pub device: Box<str>,
}

/// Parameters for one page of an audience scan.
pub struct PageOf<'a> {
    pub app: &'a AppName,
    pub audience: &'a Audience,
    pub provider: Option<ProviderKind>,
    pub zones: Option<&'a Zones>,
}

/// One page of recipients returned by [`Store::page`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub recipients: Vec<Recipient>,
    /// `None` when the scan has reached the end.
    pub last: Option<Key>,
    /// Raw rows scanned in this page (at most [`PAGE_SIZE`]).
    pub scanned: u32,
}

/// Result of [`Store::preview_audience`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudiencePreview {
    pub devices: u64,
    pub users: u64,
    pub by_provider: BTreeMap<ProviderKind, u64>,
    pub is_complete: bool,
}

/// Scans up to `$4` devices of app `$1` in primary-key order after `($2, $3)`.
pub(super) const EVERYONE_PAGE: Sql = Sql::same(
    "
        SELECT user_id, device_id, provider, time_zone, removed_at
        FROM devices
        WHERE app = $1 AND (user_id, device_id) > ($2, $3)
        ORDER BY user_id, device_id
        LIMIT $4",
);

/// Scans up to `$5` subscriptions of app `$1` and topic `$2` in primary-key order after `($3, $4)`
/// and joins their devices by primary key. A device-level subscription whose user also holds a
/// whole-user subscription (`device_id = ''`) is flagged `covered = 1` so every device appears once,
/// even when the two subscription rows fall on different pages.
pub(super) const TOPIC_PAGE: Sql = Sql {
    sqlite: "
        WITH subs AS MATERIALIZED (
            SELECT app, topic, user_id, device_id
            FROM subscriptions
            WHERE app = $1 AND topic = $2 AND (user_id, device_id) > ($3, $4)
            ORDER BY user_id, device_id
            LIMIT $5
        )
        SELECT s.user_id, s.device_id,
            CASE WHEN s.device_id = '' THEN 0
                 WHEN EXISTS (
                     SELECT 1 FROM subscriptions u
                     WHERE u.app = s.app AND u.topic = s.topic
                         AND u.user_id = s.user_id AND u.device_id = ''
                 ) THEN 1 ELSE 0 END,
            d.device_id, d.provider, d.time_zone, d.removed_at
        FROM subs s
        LEFT JOIN devices d ON d.app = s.app AND d.user_id = s.user_id
            AND (s.device_id = '' OR d.device_id = s.device_id)
        ORDER BY s.user_id, s.device_id, d.device_id",
    postgres: "
        WITH subs AS MATERIALIZED (
            SELECT app, topic, user_id, device_id
            FROM subscriptions
            WHERE app = $1 AND topic = $2 AND (user_id, device_id) > ($3, $4)
            ORDER BY user_id, device_id
            LIMIT $5
        )
        SELECT s.user_id, s.device_id,
            CASE WHEN s.device_id = '' THEN 0
                 WHEN EXISTS (
                     SELECT 1 FROM subscriptions u
                     WHERE u.app = s.app AND u.topic = s.topic
                         AND u.user_id = s.user_id AND u.device_id = ''
                 ) THEN 1 ELSE 0 END,
            d.device_id, d.provider, d.time_zone, d.removed_at
        FROM subs s
        LEFT JOIN LATERAL (
            SELECT device_id, provider, time_zone, removed_at
            FROM devices
            WHERE app = s.app AND user_id = s.user_id
                AND (s.device_id = '' OR device_id = s.device_id)
            OFFSET 0
        ) d ON true
        ORDER BY s.user_id, s.device_id, d.device_id",
};

/// Scans up to `$4` devices of app `$1` in primary-key order after `($2, $3)` with all columns
/// needed for Rust-side filter evaluation.
pub(super) const FILTER_PAGE: Sql = Sql::same(
    "
        SELECT user_id, device_id, platform, provider, language, time_zone, app_version,
            version_number, CAST(attributes AS TEXT), registered_at, removed_at
        FROM devices
        WHERE app = $1 AND (user_id, device_id) > ($2, $3)
        ORDER BY user_id, device_id
        LIMIT $4",
);

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Reader, EVERYONE_PAGE),
    (super::sql::PlanKind::Reader, TOPIC_PAGE),
    (super::sql::PlanKind::Reader, FILTER_PAGE),
];

/// One page of [`Store::tagged_page`].
pub struct TaggedPage<T> {
    pub entries: Vec<(Recipient, T)>,
    /// `None` when the scan has reached the end.
    pub last: Option<Key>,
    scanned: u32,
}

impl Store {
    /// Reads one page of up to [`PAGE_SIZE`] rows of an audience by primary key.
    pub async fn page(&self, of: &PageOf<'_>, after: Option<&Key>) -> Result<Page, StoreError> {
        let is_wanted = |provider, zone: Option<&str>| {
            let is_wanted = of.provider.is_none_or(|wanted| wanted == provider)
                && of.zones.is_none_or(|zones| zones.matches(zone));
            is_wanted.then_some(())
        };
        let (app, audience) = (of.app, of.audience);
        let page = self
            .page_entries(app, audience, after, PAGE_SIZE, is_wanted)
            .await?;
        Ok(Page {
            recipients: page
                .entries
                .into_iter()
                .map(|(recipient, _)| recipient)
                .collect(),
            last: page.last,
            scanned: page.scanned,
        })
    }

    /// Like [`Self::page`], but `tag` tells for the provider and the time zone of a device whether it is
    /// on the page, and what to call it there.
    pub async fn tagged_page<T: Send>(
        &self,
        app: &AppName,
        audience: &Audience,
        after: Option<&Key>,
        tag: impl FnMut(ProviderKind, Option<&str>) -> Option<T> + Send,
    ) -> Result<TaggedPage<T>, StoreError> {
        self.page_entries(app, audience, after, PAGE_SIZE, tag)
            .await
    }

    /// Walks pages of an audience for at most [`PREVIEW_BUDGET`] (5 s), counting devices, unique
    /// users, and devices per provider.
    pub async fn preview_audience(
        &self,
        app: &AppName,
        audience: &Audience,
    ) -> Result<AudiencePreview, StoreError> {
        self.preview_audience_with_budget(app, audience, PREVIEW_BUDGET)
            .await
    }

    /// Like [`Self::preview_audience`], with an explicit wall-clock time budget.
    pub async fn preview_audience_with_budget(
        &self,
        app: &AppName,
        audience: &Audience,
        budget: Duration,
    ) -> Result<AudiencePreview, StoreError> {
        let started = Instant::now();
        let mut preview = AudiencePreview::default();
        let mut after: Option<Key> = None;
        // Every audience scan returns rows ordered by `user_id`, so counting unique users needs
        // only the last seen user ID (O(1) memory even for millions of users).
        let mut last_user: Option<Box<str>> = None;
        loop {
            let by_provider = |provider, _: Option<&str>| Some(provider);
            let page = self
                .tagged_page(app, audience, after.as_ref(), by_provider)
                .await?;
            for (recipient, provider) in page.entries {
                preview.devices += 1;
                *preview.by_provider.entry(provider).or_default() += 1;
                if last_user.as_deref() != Some(&*recipient.user) {
                    preview.users += 1;
                    last_user = Some(recipient.user);
                }
            }
            match page.last {
                None => {
                    preview.is_complete = true;
                    break;
                }
                Some(cursor) => {
                    if started.elapsed() >= budget {
                        preview.is_complete = false;
                        break;
                    }
                    after = Some(cursor);
                }
            }
        }
        Ok(preview)
    }

    async fn page_entries<T>(
        &self,
        app: &AppName,
        audience: &Audience,
        after: Option<&Key>,
        limit: usize,
        tag: impl FnMut(ProviderKind, Option<&str>) -> Option<T>,
    ) -> Result<TaggedPage<T>, StoreError> {
        match audience {
            Audience::Everyone => self.page_everyone(app, after, limit, tag).await,
            Audience::Topic(topic) => self.page_topic(app, topic, after, limit, tag).await,
            Audience::Filter(filter) => self.page_filter(app, filter, after, limit, tag).await,
        }
    }

    async fn page_everyone<T>(
        &self,
        app: &AppName,
        after: Option<&Key>,
        limit: usize,
        mut tag: impl FnMut(ProviderKind, Option<&str>) -> Option<T>,
    ) -> Result<TaggedPage<T>, StoreError> {
        let after_user = after.map_or("", |key| &*key.user);
        let after_device = after.map_or("", |key| &*key.device);
        let query = sqlx::query(self.text(EVERYONE_PAGE))
            .bind(&**app)
            .bind(after_user)
            .bind(after_device)
            .bind(limit as i64);
        let rows = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;
        let scanned = rows.len() as u32;
        let last = if rows.len() == limit {
            rows.last()
                .map(|last| {
                    Ok::<_, sqlx::Error>(Key {
                        user: row::text(last, 0)?,
                        device: row::text(last, 1)?,
                    })
                })
                .transpose()
                .map_err(|error| self.engine.failure(error))?
        } else {
            None
        };
        let mut entries = Vec::new();
        for item in &rows {
            let removed_at: Option<Millis> = item
                .try_get(4)
                .map_err(|error| self.engine.failure(error))?;
            if removed_at.is_some() {
                continue;
            }
            let Ok(provider) = row::number::<ProviderKind>(item, 2) else {
                continue;
            };
            let time_zone: Option<&str> = item
                .try_get(3)
                .map_err(|error| self.engine.failure(error))?;
            let Some(tag) = tag(provider, time_zone) else {
                continue;
            };
            let user = row::text(item, 0).map_err(|error| self.engine.failure(error))?;
            let device = row::text(item, 1).map_err(|error| self.engine.failure(error))?;
            entries.push((
                Recipient {
                    user,
                    device: Some(device),
                },
                tag,
            ));
        }
        Ok(TaggedPage {
            entries,
            last,
            scanned,
        })
    }

    async fn page_topic<T>(
        &self,
        app: &AppName,
        topic: &str,
        after: Option<&Key>,
        limit: usize,
        mut tag: impl FnMut(ProviderKind, Option<&str>) -> Option<T>,
    ) -> Result<TaggedPage<T>, StoreError> {
        let after_user = after.map_or("", |key| &*key.user);
        let after_device = after.map_or("", |key| &*key.device);
        let query = sqlx::query(self.text(TOPIC_PAGE))
            .bind(&**app)
            .bind(topic)
            .bind(after_user)
            .bind(after_device)
            .bind(limit as i64);
        let rows = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;

        let mut scanned: u32 = 0;
        let mut last_sub: Option<(Box<str>, Box<str>)> = None;
        let mut entries = Vec::new();

        for item in &rows {
            let sub_user: &str = item
                .try_get(0)
                .map_err(|error| self.engine.failure(error))?;
            let sub_device: &str = item
                .try_get(1)
                .map_err(|error| self.engine.failure(error))?;
            let is_new_sub = last_sub
                .as_ref()
                .is_none_or(|(user, device)| &**user != sub_user || &**device != sub_device);
            if is_new_sub {
                scanned += 1;
                last_sub = Some((sub_user.into(), sub_device.into()));
            }
            let covered: i64 = item
                .try_get(2)
                .map_err(|error| self.engine.failure(error))?;
            if covered == 1 {
                continue;
            }
            let Some(device_id) =
                row::optional_text(item, 3).map_err(|error| self.engine.failure(error))?
            else {
                continue;
            };
            let removed_at: Option<Millis> = item
                .try_get(6)
                .map_err(|error| self.engine.failure(error))?;
            if removed_at.is_some() {
                continue;
            }
            let Ok(Some(provider)) = row::optional_number::<ProviderKind>(item, 4) else {
                continue;
            };
            let time_zone: Option<&str> = item
                .try_get(5)
                .map_err(|error| self.engine.failure(error))?;
            let Some(tag) = tag(provider, time_zone) else {
                continue;
            };
            entries.push((
                Recipient {
                    user: sub_user.into(),
                    device: Some(device_id),
                },
                tag,
            ));
        }

        let last = (scanned as usize == limit)
            .then_some(last_sub)
            .flatten()
            .map(|(user, device)| Key { user, device });

        Ok(TaggedPage {
            entries,
            last,
            scanned,
        })
    }

    async fn page_filter<T>(
        &self,
        app: &AppName,
        filter: &Filter,
        after: Option<&Key>,
        limit: usize,
        mut tag: impl FnMut(ProviderKind, Option<&str>) -> Option<T>,
    ) -> Result<TaggedPage<T>, StoreError> {
        let after_user = after.map_or("", |key| &*key.user);
        let after_device = after.map_or("", |key| &*key.device);
        let query = sqlx::query(self.text(FILTER_PAGE))
            .bind(&**app)
            .bind(after_user)
            .bind(after_device)
            .bind(limit as i64);
        let rows = self
            .read(async |connection| query.fetch_all(connection).await)
            .await?;
        let scanned = rows.len() as u32;
        let last = if rows.len() == limit {
            rows.last()
                .map(|last| {
                    Ok::<_, sqlx::Error>(Key {
                        user: row::text(last, 0)?,
                        device: row::text(last, 1)?,
                    })
                })
                .transpose()
                .map_err(|error| self.engine.failure(error))?
        } else {
            None
        };

        let at = now();
        let needs_attributes = filter.uses_attributes();
        let mut entries = Vec::new();
        for item in &rows {
            let removed_at: Option<Millis> = item
                .try_get(10)
                .map_err(|error| self.engine.failure(error))?;
            if removed_at.is_some() {
                continue;
            }
            let Ok(platform) = row::number::<Platform>(item, 2) else {
                continue;
            };
            let Ok(provider) = row::number::<ProviderKind>(item, 3) else {
                continue;
            };
            let time_zone: Option<&str> = item
                .try_get(5)
                .map_err(|error| self.engine.failure(error))?;
            let Some(tag) = tag(provider, time_zone) else {
                continue;
            };
            let language: Option<&str> = item
                .try_get(4)
                .map_err(|error| self.engine.failure(error))?;
            let app_version: Option<&str> = item
                .try_get(6)
                .map_err(|error| self.engine.failure(error))?;
            let version_number: Option<i64> = item
                .try_get(7)
                .map_err(|error| self.engine.failure(error))?;
            let registered_at: Millis = item
                .try_get(9)
                .map_err(|error| self.engine.failure(error))?;
            let parsed_attrs: Option<Map<String, Value>> = if needs_attributes {
                let raw: Option<&str> = item
                    .try_get(8)
                    .map_err(|error| self.engine.failure(error))?;
                raw.and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok())
            } else {
                None
            };
            let snapshot = FilterDevice {
                platform,
                language,
                app_version,
                version_number,
                registered_at,
                attributes: parsed_attrs.as_ref(),
            };
            if !filter.matches(&snapshot, at) {
                continue;
            }
            let user = row::text(item, 0).map_err(|error| self.engine.failure(error))?;
            let device = row::text(item, 1).map_err(|error| self.engine.failure(error))?;
            entries.push((
                Recipient {
                    user,
                    device: Some(device),
                },
                tag,
            ));
        }

        Ok(TaggedPage {
            entries,
            last,
            scanned,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, value::to_raw_value};
    use sqlx::{AssertSqlSafe, Executor};

    use super::*;
    use crate::{
        audience::version_number,
        store::{Registration, testing::TestDatabase},
        testing::{apns, fcm},
    };

    fn reg(
        user: &str,
        device: &str,
        platform: Platform,
        address: crate::message::Address,
    ) -> Registration {
        Registration {
            app: "shop".into(),
            user: user.into(),
            device: device.into(),
            platform,
            address,
            language: None,
            time_zone: None,
            app_version: None,
            version_number: None,
            attributes: None,
            encryption: None,
            replaces: None,
            confirm_hash: None,
        }
    }

    #[tokio::test]
    async fn topic_deduplicates_user_and_device_subscriptions_across_pages() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app: AppName = "shop".into();

        store
            .register(vec![
                reg("ann", "phone", Platform::Ios, apns("a1")),
                reg("ann", "tablet", Platform::Ios, apns("a2")),
                reg("bob", "phone", Platform::Android, fcm("b1")),
                reg("bob", "tablet", Platform::Android, fcm("b2")),
                reg("cat", "phone", Platform::Ios, apns("c1")),
            ])
            .await
            .unwrap();
        // Remove cat's device so it is excluded from topic results.
        store.unregister(&app, "cat", "phone").await.unwrap();

        // ann subscribed both as a whole user AND on phone; bob only on tablet; cat as a whole;
        // ghost has no devices.
        store
            .change_subscriptions(
                &app,
                "news",
                &[
                    ("ann".into(), "".into()),
                    ("ann".into(), "phone".into()),
                    ("bob".into(), "tablet".into()),
                    ("cat".into(), "".into()),
                    ("ghost".into(), "".into()),
                ],
                &[],
            )
            .await
            .unwrap();

        let audience = Audience::Topic("news".into());
        // Page with limit 1 so `("ann", "")` and `("ann", "phone")` land on DIFFERENT pages.
        let mut collected = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        loop {
            let by_provider = |provider, _: Option<&str>| Some(provider);
            let page = store.page_entries(&app, &audience, cursor.as_ref(), 1, by_provider);
            let page = page.await.unwrap();
            pages += 1;
            collected.extend(
                page.entries
                    .into_iter()
                    .map(|(r, p)| (r.user, r.device.unwrap(), p)),
            );
            cursor = page.last;
            if cursor.is_none() {
                break;
            }
        }
        assert!(pages >= 5, "should step through every subscription row");
        assert_eq!(
            collected,
            [
                ("ann".into(), "phone".into(), ProviderKind::Apns),
                ("ann".into(), "tablet".into(), ProviderKind::Apns),
                ("bob".into(), "tablet".into(), ProviderKind::Fcm),
            ]
        );

        let preview = store.preview_audience(&app, &audience).await.unwrap();
        assert!(preview.is_complete);
        assert_eq!(preview.devices, 3);
        assert_eq!(preview.users, 2);
        assert_eq!(
            preview.by_provider,
            BTreeMap::from([(ProviderKind::Apns, 2), (ProviderKind::Fcm, 1)])
        );
    }

    #[tokio::test]
    async fn filter_evaluates_in_rust_and_caps_empty_match_pages() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let app: AppName = "shop".into();

        let mut ann = reg("ann", "phone", Platform::Ios, apns("a1"));
        ann.language = Some("de-CH".into());
        ann.time_zone = Some("Europe/Zurich".into());
        ann.app_version = Some("3.5.0".into());
        ann.version_number = version_number("3.5.0");
        ann.attributes = Some(to_raw_value(&json!({ "plan": "pro" })).unwrap());

        let mut bob = reg("bob", "phone", Platform::Android, fcm("b1"));
        bob.language = Some("en-US".into());
        bob.app_version = Some("dev".into());
        bob.version_number = None;
        bob.attributes = Some(to_raw_value(&json!({ "plan": "free" })).unwrap());

        store.register(vec![ann, bob]).await.unwrap();

        let filter = Filter::parse(&json!({
            "all": [
                { "platform": ["ios"] },
                { "language": "de" },
                { "app_version": { "at_least": "3.2" } },
                { "attribute": "plan", "is": "pro" }
            ]
        }))
        .unwrap();
        let audience = Audience::Filter(Box::new(filter));
        let page = store
            .page(
                &PageOf {
                    app: &app,
                    audience: &audience,
                    provider: None,
                    zones: None,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(page.scanned, 2);
        assert!(page.last.is_none());
        assert_eq!(page.recipients.len(), 1);
        assert_eq!(&*page.recipients[0].user, "ann");

        // A filter that matches nobody still returns after PAGE_SIZE rows with `last: Some(...)`.
        let count = (PAGE_SIZE + 10) as u32;
        let (numbers, id) = match store.engine {
            super::super::Engine::Sqlite => (
                format!(
                    "RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})"
                ),
                "unhex(printf('%032x', i))",
            ),
            super::super::Engine::Postgres => (
                format!("n(i) AS (SELECT generate_series(1, {count}))"),
                "decode(lpad(to_hex(i), 32, '0'), 'hex')",
            ),
        };
        let insert = format!(
            "WITH {numbers} INSERT INTO devices (app, user_id, device_id, platform, provider, \
             address, address_hash, created_at, registered_at, changed_at) \
             SELECT 'shop', printf_or_user, 'd', 3, 2, 'tok' || i, {id}, 1, 1, 1 FROM n"
        )
        .replace(
            "printf_or_user",
            match store.engine {
                super::super::Engine::Sqlite => "printf('z%05d', i)",
                super::super::Engine::Postgres => "'z' || lpad(i::text, 5, '0')",
            },
        );
        let mut conn = store.writer.connect().await;
        conn.execute(AssertSqlSafe(insert)).await.unwrap();

        let impossible = Audience::Filter(Box::new(
            Filter::parse(&json!({ "platform": ["kaios"] })).unwrap(),
        ));
        let of = PageOf {
            app: &app,
            audience: &impossible,
            provider: None,
            zones: None,
        };
        let first = store.page(&of, None).await.unwrap();
        assert!(first.recipients.is_empty());
        assert_eq!(first.scanned, PAGE_SIZE as u32);
        assert!(first.last.is_some());

        let second = store.page(&of, first.last.as_ref()).await.unwrap();
        assert!(second.recipients.is_empty());
        assert_eq!(second.scanned, 12);
        assert!(second.last.is_none());

        // Zero-duration budget returns `is_complete = false` after the first full page.
        let partial = store
            .preview_audience_with_budget(&app, &impossible, Duration::ZERO)
            .await
            .unwrap();
        assert!(!partial.is_complete);
    }
}
