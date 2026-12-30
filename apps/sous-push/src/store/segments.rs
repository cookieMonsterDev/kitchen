//! Named audience segment persistence (Phase 2A).

use sqlx::{Row, any::AnyRow};
use tracing::error;

use super::{Queue, Store, StoreError, row, sql::Sql};
use crate::{
    audience::Filter,
    model::{AppName, Millis, now},
};

/// A stored named segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentRecord {
    pub name: Box<str>,
    pub filter: Filter,
    pub updated_at: Millis,
}

/// `$1`: app, `$2`: name, `$3`: filter JSON, `$4`: updated_at.
pub(super) const PUT_SEGMENT: Sql = Sql::same(
    "
        INSERT INTO segments (app, name, filter, updated_at)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (app, name) DO UPDATE SET
            filter = excluded.filter,
            updated_at = excluded.updated_at",
);

/// `$1`: app, `$2`: name.
pub(super) const GET_SEGMENT: Sql = Sql::same(
    "
        SELECT name, filter, updated_at
        FROM segments
        WHERE app = $1 AND name = $2",
);

/// `$1`: app.
pub(super) const LIST_SEGMENTS: Sql = Sql::same(
    "
        SELECT name, filter, updated_at
        FROM segments
        WHERE app = $1
        ORDER BY name",
);

/// `$1`: app, `$2`: name.
pub(super) const DELETE_SEGMENT: Sql = Sql::same(
    "
        DELETE FROM segments
        WHERE app = $1 AND name = $2",
);

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, PUT_SEGMENT),
    (super::sql::PlanKind::Batch, DELETE_SEGMENT),
    (super::sql::PlanKind::Reader, GET_SEGMENT),
    (super::sql::PlanKind::Reader, LIST_SEGMENTS),
];

fn read_segment(item: &AnyRow) -> sqlx::Result<SegmentRecord> {
    let name = row::text(item, 0)?;
    let filter_text: &str = item.try_get(1)?;
    let filter = Filter::from_json(filter_text).map_err(row::wrong(1))?;
    let updated_at: Millis = item.try_get(2)?;
    Ok(SegmentRecord {
        name,
        filter,
        updated_at,
    })
}

impl Store {
    /// Creates or replaces a named segment and returns the stored record.
    pub async fn put_segment(
        &self,
        app: &AppName,
        name: &str,
        filter: &Filter,
    ) -> Result<SegmentRecord, StoreError> {
        let sql = self.text(PUT_SEGMENT);
        let filter_json = filter.to_string();
        let updated_at = now();
        let input = (app.clone(), Box::<str>::from(name), filter_json, updated_at);
        self.writer
            .run(
                Queue::Other,
                input,
                move |(app, name, filter_json, updated_at), connection| {
                    Box::pin(async move {
                        sqlx::query(sql)
                            .bind(&**app)
                            .bind(&**name)
                            .bind(&**filter_json)
                            .bind(*updated_at)
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                },
            )
            .await?;
        Ok(SegmentRecord {
            name: name.into(),
            filter: filter.clone(),
            updated_at,
        })
    }

    /// Reads one segment by name.
    pub async fn segment(
        &self,
        app: &AppName,
        name: &str,
    ) -> Result<Option<SegmentRecord>, StoreError> {
        let query = sqlx::query(self.text(GET_SEGMENT)).bind(&**app).bind(name);
        self.read(async |connection| {
            let found = query.fetch_optional(connection).await?;
            found.as_ref().map(read_segment).transpose()
        })
        .await
    }

    /// Lists all segments of an app ordered by name. One unreadable row never stops the others.
    pub async fn segments(&self, app: &AppName) -> Result<Vec<SegmentRecord>, StoreError> {
        let query = sqlx::query(self.text(LIST_SEGMENTS)).bind(&**app);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            let segments = rows.iter().filter_map(|item| {
                row::read(|| read_segment(item))
                    .map_err(|error| {
                        error!(%app, %error, "cannot read a segment, so it is not listed");
                    })
                    .ok()
            });
            Ok(segments.collect())
        })
        .await
    }

    /// Deletes a segment by name. Returns `false` when no such segment existed.
    pub async fn delete_segment(&self, app: &AppName, name: &str) -> Result<bool, StoreError> {
        let sql = self.text(DELETE_SEGMENT);
        let input = (app.clone(), Box::<str>::from(name));
        self.writer
            .run(Queue::Other, input, move |(app, name), connection| {
                Box::pin(async move {
                    let deleted = sqlx::query(sql)
                        .bind(&**app)
                        .bind(&**name)
                        .execute(connection)
                        .await?
                        .rows_affected();
                    Ok(deleted > 0)
                })
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::testing::TestDatabase;

    #[tokio::test]
    async fn puts_gets_lists_and_deletes_segments() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let shop: AppName = "shop".into();
        let blog: AppName = "blog".into();

        let ios = Filter::parse(&json!({ "platform": ["ios"] })).unwrap();
        let pro = Filter::parse(&json!({ "attribute": "plan", "is": "pro" })).unwrap();

        let saved = store.put_segment(&shop, "ios-users", &ios).await.unwrap();
        assert_eq!(&*saved.name, "ios-users");
        assert_eq!(saved.filter, ios);

        store.put_segment(&shop, "a-pro", &pro).await.unwrap();
        store.put_segment(&blog, "ios-users", &ios).await.unwrap();

        let loaded = store.segment(&shop, "ios-users").await.unwrap().unwrap();
        assert_eq!(loaded, saved);
        assert!(store.segment(&shop, "missing").await.unwrap().is_none());

        let listed = store.segments(&shop).await.unwrap();
        let names: Vec<_> = listed.iter().map(|seg| &*seg.name).collect();
        assert_eq!(names, ["a-pro", "ios-users"]);

        // Upsert replaces filter.
        let updated = store.put_segment(&shop, "ios-users", &pro).await.unwrap();
        assert_eq!(updated.filter, pro);
        assert_eq!(
            store
                .segment(&shop, "ios-users")
                .await
                .unwrap()
                .unwrap()
                .filter,
            pro
        );

        assert!(store.delete_segment(&shop, "ios-users").await.unwrap());
        assert!(!store.delete_segment(&shop, "ios-users").await.unwrap());
        assert!(store.segment(&shop, "ios-users").await.unwrap().is_none());
        // Other app is unaffected.
        assert!(store.segment(&blog, "ios-users").await.unwrap().is_some());
    }
}
