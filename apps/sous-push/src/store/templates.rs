//! Message template persistence (Phase 3A).

use std::collections::HashMap;

use sqlx::{Row, any::AnyRow};
use tracing::error;

use super::{Queue, Store, StoreError, row, sql::Sql};
use crate::{
    model::{AppName, Millis, now},
    templates::{Languages, extract_variables},
};

/// A stored localized message template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateRecord {
    pub name: Box<str>,
    pub version: u32,
    pub variables: Vec<Box<str>>,
    pub languages: Languages,
    pub updated_at: Millis,
}

/// `$1`: app, `$2`: name, `$3`: languages JSON, `$4`: updated_at.
/// Inserts version 1 or bumps version on update, returning the resulting version.
pub(super) const PUT_TEMPLATE: Sql = Sql::same(
    "
        INSERT INTO templates (app, name, version, languages, updated_at)
        VALUES ($1, $2, 1, $3, $4)
        ON CONFLICT (app, name) DO UPDATE SET
            version = templates.version + 1,
            languages = excluded.languages,
            updated_at = excluded.updated_at
        RETURNING CAST(version AS BIGINT)",
);

/// `$1`: app, `$2`: name.
pub(super) const GET_TEMPLATE: Sql = Sql::same(
    "
        SELECT name, CAST(version AS BIGINT), languages, updated_at
        FROM templates
        WHERE app = $1 AND name = $2",
);

/// `$1`: app, `$2`: JSON array of template names.
pub(super) const GET_TEMPLATES: Sql = Sql {
    sqlite: "
        SELECT name, CAST(version AS BIGINT), languages, updated_at
        FROM templates
        WHERE app = $1 AND name IN (SELECT value FROM json_each($2))",
    postgres: "
        SELECT name, CAST(version AS BIGINT), languages, updated_at
        FROM templates
        WHERE app = $1
            AND name = ANY(ARRAY(SELECT x FROM jsonb_array_elements_text($2::jsonb) r(x)))",
};

/// `$1`: app.
pub(super) const LIST_TEMPLATES: Sql = Sql::same(
    "
        SELECT name, CAST(version AS BIGINT), languages, updated_at
        FROM templates
        WHERE app = $1
        ORDER BY name",
);

/// `$1`: app, `$2`: name.
pub(super) const DELETE_TEMPLATE: Sql = Sql::same(
    "
        DELETE FROM templates
        WHERE app = $1 AND name = $2",
);

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, PUT_TEMPLATE),
    (super::sql::PlanKind::Batch, DELETE_TEMPLATE),
    (super::sql::PlanKind::Batch, GET_TEMPLATES),
    (super::sql::PlanKind::Reader, GET_TEMPLATE),
    (super::sql::PlanKind::Reader, LIST_TEMPLATES),
];

fn read_template(item: &AnyRow) -> sqlx::Result<TemplateRecord> {
    let name = row::text(item, 0)?;
    let version: u32 = row::number(item, 1)?;
    let languages: Languages = row::json(item, 2)?;
    let updated_at: Millis = item.try_get(3)?;
    let variables = extract_variables(&languages);
    Ok(TemplateRecord {
        name,
        version,
        variables,
        languages,
        updated_at,
    })
}

impl Store {
    /// Creates or replaces a template, incrementing its version, and returns the stored record.
    pub async fn put_template(
        &self,
        app: &AppName,
        name: &str,
        languages: &Languages,
        variables: Vec<Box<str>>,
    ) -> Result<TemplateRecord, StoreError> {
        let sql = self.text(PUT_TEMPLATE);
        let languages_json = serde_json::to_string(languages).expect("languages are plain JSON");
        let updated_at = now();
        let input = (
            app.clone(),
            Box::<str>::from(name),
            languages_json,
            updated_at,
        );
        let version: u32 = self
            .writer
            .run(
                Queue::Other,
                input,
                move |(app, name, languages_json, updated_at), connection| {
                    Box::pin(async move {
                        let item = sqlx::query(sql)
                            .bind(&**app)
                            .bind(&**name)
                            .bind(&**languages_json)
                            .bind(*updated_at)
                            .fetch_one(connection)
                            .await?;
                        row::number(&item, 0)
                    })
                },
            )
            .await?;
        Ok(TemplateRecord {
            name: name.into(),
            version,
            variables,
            languages: languages.clone(),
            updated_at,
        })
    }

    /// Reads one template by name.
    pub async fn template(
        &self,
        app: &AppName,
        name: &str,
    ) -> Result<Option<TemplateRecord>, StoreError> {
        let query = sqlx::query(self.text(GET_TEMPLATE)).bind(&**app).bind(name);
        self.read(async |connection| {
            let found = query.fetch_optional(connection).await?;
            found.as_ref().map(read_template).transpose()
        })
        .await
    }

    /// Reads a batch of templates by name in a single query.
    pub async fn templates_by_name(
        &self,
        app: &AppName,
        names: &[&str],
    ) -> Result<HashMap<Box<str>, TemplateRecord>, StoreError> {
        if names.is_empty() {
            return Ok(HashMap::new());
        }
        let names_json = serde_json::to_string(names).expect("names are strings");
        let query = sqlx::query(self.text(GET_TEMPLATES))
            .bind(&**app)
            .bind(names_json);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            let mut found = HashMap::with_capacity(rows.len());
            for item in &rows {
                if let Ok(record) = row::read(|| read_template(item)).map_err(|error| {
                    error!(%app, %error, "cannot read a template, so it is skipped");
                }) {
                    found.insert(record.name.clone(), record);
                }
            }
            Ok(found)
        })
        .await
    }

    /// Lists all templates of an app ordered by name. One unreadable row never stops the others.
    pub async fn templates(&self, app: &AppName) -> Result<Vec<TemplateRecord>, StoreError> {
        let query = sqlx::query(self.text(LIST_TEMPLATES)).bind(&**app);
        self.read(async |connection| {
            let rows = query.fetch_all(connection).await?;
            let templates = rows.iter().filter_map(|item| {
                row::read(|| read_template(item))
                    .map_err(|error| {
                        error!(%app, %error, "cannot read a template, so it is not listed");
                    })
                    .ok()
            });
            Ok(templates.collect())
        })
        .await
    }

    /// Deletes a template by name. Returns `false` when no such template existed.
    pub async fn delete_template(&self, app: &AppName, name: &str) -> Result<bool, StoreError> {
        let sql = self.text(DELETE_TEMPLATE);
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
    use std::{collections::BTreeMap, sync::Arc};

    use super::*;
    use crate::{
        message::{Content, Extras, Message, Texts},
        reason::Reason,
        store::{NewMessage, testing::TestDatabase},
        templates::render_all,
        testing::{message, user},
    };

    fn texts(title: &str, text: &str) -> Texts {
        Texts {
            title: Some(title.into()),
            subtitle: None,
            text: Some(text.into()),
        }
    }

    #[tokio::test]
    async fn puts_bumps_version_gets_lists_batches_and_deletes_templates() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let shop: AppName = "shop".into();
        let blog: AppName = "blog".into();

        let v1_langs = BTreeMap::from([
            ("en".into(), texts("Order {{ id }}", "Ready")),
            ("de".into(), texts("Bestellung {{ id }}", "Bereit")),
        ]);
        let v1 = store
            .put_template(&shop, "order-ready", &v1_langs, vec!["id".into()])
            .await
            .unwrap();
        assert_eq!((&*v1.name, v1.version), ("order-ready", 1));
        assert_eq!(v1.variables, vec!["id".into()]);

        let welcome_langs = BTreeMap::from([("en".into(), texts("Welcome", "Hello"))]);
        store
            .put_template(&shop, "a-welcome", &welcome_langs, Vec::new())
            .await
            .unwrap();
        store
            .put_template(&blog, "order-ready", &v1_langs, vec!["id".into()])
            .await
            .unwrap();

        let loaded = store.template(&shop, "order-ready").await.unwrap().unwrap();
        assert_eq!(loaded, v1);
        assert!(store.template(&shop, "missing").await.unwrap().is_none());

        let listed = store.templates(&shop).await.unwrap();
        let names: Vec<_> = listed.iter().map(|tpl| &*tpl.name).collect();
        assert_eq!(names, ["a-welcome", "order-ready"]);

        let batched = store
            .templates_by_name(&shop, &["order-ready", "a-welcome", "missing"])
            .await
            .unwrap();
        assert_eq!(batched.len(), 2);
        assert!(batched.contains_key("order-ready"));
        assert!(batched.contains_key("a-welcome"));

        // Updating bumps version to 2.
        let v2_langs = BTreeMap::from([("en".into(), texts("Updated {{ id }}", "Shipped"))]);
        let v2 = store
            .put_template(&shop, "order-ready", &v2_langs, vec!["id".into()])
            .await
            .unwrap();
        assert_eq!(v2.version, 2);
        assert_eq!(
            store
                .template(&shop, "order-ready")
                .await
                .unwrap()
                .unwrap()
                .version,
            2
        );

        assert!(store.delete_template(&shop, "order-ready").await.unwrap());
        assert!(!store.delete_template(&shop, "order-ready").await.unwrap());
        assert!(
            store
                .template(&shop, "order-ready")
                .await
                .unwrap()
                .is_none()
        );
        // Other app is unaffected.
        assert!(
            store
                .template(&blog, "order-ready")
                .await
                .unwrap()
                .is_some()
        );
    }

    /// Because all languages are rendered into the message at accept time, modifying or deleting
    /// the template while a message waits does not change its stored rendered content.
    #[tokio::test]
    async fn updating_a_template_does_not_change_a_waiting_message() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let shop: AppName = "shop".into();

        let v1_langs = BTreeMap::from([
            ("en".into(), texts("Order {{ id }}", "Old text")),
            ("de".into(), texts("Bestellung {{ id }}", "Alter Text")),
        ]);
        let record = store
            .put_template(&shop, "order", &v1_langs, vec!["id".into()])
            .await
            .unwrap();
        let supplied = BTreeMap::from([("id".into(), "42".into())]);
        let (translations, fallback) =
            render_all(&record.languages, &record.variables, &supplied, "en").unwrap();

        let waiting = Arc::new(Message {
            content: Content {
                extras: Some(Box::new(Extras {
                    translations,
                    fallback_language: Some(fallback),
                    ..Extras::default()
                })),
                ..Content::default()
            },
            ..message([user("ann")])
        });
        let due_at = waiting.id.created_at() - 1;
        store
            .accept_now(
                vec![NewMessage {
                    message: Arc::clone(&waiting),
                    waits_for: Some((due_at, Reason::Scheduled)),
                }],
                None,
            )
            .await
            .unwrap();

        // Update the template to completely different text while the message waits.
        let v2_langs = BTreeMap::from([("en".into(), texts("New {{ id }}", "New text"))]);
        store
            .put_template(&shop, "order", &v2_langs, vec!["id".into()])
            .await
            .unwrap();

        // Taking the waiting message returns the original rendered translations.
        let taken = store
            .take_messages(store.lease().node(), waiting.lane, 10)
            .await
            .unwrap();
        assert_eq!(taken.len(), 1);
        let extras = taken[0].content.extras.as_deref().unwrap();
        assert_eq!(extras.translations["en"].text.as_deref(), Some("Old text"));
        assert_eq!(
            extras.translations["de"].text.as_deref(),
            Some("Alter Text")
        );
    }
}
