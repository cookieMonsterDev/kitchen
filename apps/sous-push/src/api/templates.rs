//! Message template endpoints (Phase 3A).

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    Api,
    admission::Caller,
    error::ApiError,
    id::Names,
    request::{Entries, Text, UnreadRequest},
};
use crate::{
    config::{App, Feature, Permission, TemplatesConfig},
    message::Texts,
    store::TemplateRecord,
    templates::{
        Languages, MAX_LANGUAGES, check_languages, check_template_name, parse_variables, render_one,
    },
};

/// Maximum JSON body size for template definitions and previews (50 languages x ~4 KB).
const MAX_BODY_BYTES: usize = 256 * 1024;

pub const UNKNOWN_TEMPLATE: &str = "there is no such template";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplatePutRequest<'a> {
    #[serde(borrow)]
    languages: Entries<'a, TextsRequest<'a>, MAX_LANGUAGES>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextsRequest<'a> {
    #[serde(borrow)]
    title: Option<Text<'a>>,
    subtitle: Option<Text<'a>>,
    text: Option<Text<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplatePreviewRequest<'a> {
    #[serde(borrow)]
    language: Option<Text<'a>>,
    variables: Option<&'a RawValue>,
}

#[derive(Serialize)]
struct TemplateView<'a> {
    name: &'a str,
    version: u32,
    variables: &'a [Box<str>],
    languages: &'a Languages,
}

impl<'a> From<&'a TemplateRecord> for TemplateView<'a> {
    fn from(record: &'a TemplateRecord) -> Self {
        Self {
            name: &record.name,
            version: record.version,
            variables: &record.variables,
            languages: &record.languages,
        }
    }
}

#[derive(Serialize)]
struct TemplateListView<'a> {
    templates: Vec<TemplateView<'a>>,
}

#[derive(Serialize)]
struct TemplatePreviewView {
    language: Box<str>,
    #[serde(flatten)]
    texts: Texts,
}

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/templates", get(list))
        .route("/templates/{name}", get(read).put(put).delete(delete))
        .route("/templates/{name}/preview", post(preview))
}

fn require_templates(app: &App) -> Result<&TemplatesConfig, ApiError> {
    app.templates
        .as_ref()
        .ok_or_else(|| ApiError::feature_off("templates", &app.name, Feature::Templates.setting()))
}

async fn list(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentRead)?;
    let app = api.app(&app)?;
    let _ = require_templates(app)?;
    let records = api.node.ask(api.node.store.templates(&app.name)).await?;
    let view = TemplateListView {
        templates: records.iter().map(TemplateView::from).collect(),
    };
    Ok(Json(view).into_response())
}

async fn read(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentRead)?;
    let app = api.app(&app)?;
    let _ = require_templates(app)?;
    check_template_name(&name)?;
    let record = api
        .node
        .ask(api.node.store.template(&app.name, &name))
        .await?;
    let record = record.ok_or_else(|| ApiError::not_found(UNKNOWN_TEMPLATE))?;
    Ok(Json(TemplateView::from(&record)).into_response())
}

async fn put(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentWrite)?;
    let app = api.app(&app)?;
    let config = require_templates(app)?;
    check_template_name(&name)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let parsed: TemplatePutRequest = body.parse()?;
    if parsed.languages.0.len() > MAX_LANGUAGES {
        return Err(ApiError::invalid_request(format!(
            "languages must have 1 to {MAX_LANGUAGES} entries"
        )));
    }
    let mut languages: Languages = BTreeMap::new();
    for (tag, entry) in parsed.languages.0 {
        let texts = Texts {
            title: entry.title.map(Into::into),
            subtitle: entry.subtitle.map(Into::into),
            text: entry.text.map(Into::into),
        };
        if languages.insert(tag.into(), texts).is_some() {
            return Err(ApiError::invalid_request(
                "languages has the same language tag twice",
            ));
        }
    }
    drop(body);
    let variables = check_languages(&languages, &config.fallback_language)?;
    let saved = api
        .node
        .ask(
            api.node
                .store
                .put_template(&app.name, &name, &languages, variables),
        )
        .await?;
    Ok(Json(TemplateView::from(&saved)).into_response())
}

async fn delete(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
) -> Result<StatusCode, ApiError> {
    caller.require(&app, Permission::ContentWrite)?;
    let app = api.app(&app)?;
    let _ = require_templates(app)?;
    check_template_name(&name)?;
    let removed = api
        .node
        .ask(api.node.store.delete_template(&app.name, &name))
        .await?;
    if !removed {
        return Err(ApiError::not_found(UNKNOWN_TEMPLATE));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn preview(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentRead)?;
    let app = api.app(&app)?;
    let config = require_templates(app)?;
    check_template_name(&name)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let parsed: TemplatePreviewRequest = body.parse()?;
    let language = parsed.language.map(Box::<str>::from);
    let variables = parse_variables(parsed.variables)?;
    drop(body);
    let record = api
        .node
        .ask(api.node.store.template(&app.name, &name))
        .await?;
    let record = record.ok_or_else(|| ApiError::not_found(UNKNOWN_TEMPLATE))?;
    let (matched, texts) = render_one(
        &record.languages,
        &record.variables,
        &variables,
        language.as_deref(),
        &config.fallback_language,
    )?;
    Ok(Json(TemplatePreviewView {
        language: matched,
        texts,
    })
    .into_response())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{api::testing::TestApi, config::TemplatesConfig, testing::APP};

    const PATH: &str = "/v1/apps/shop/templates";

    async fn api_with_templates() -> TestApi {
        TestApi::with(|config| {
            let app = config.apps.get_mut(APP).unwrap();
            Arc::get_mut(app).unwrap().templates = Some(TemplatesConfig {
                fallback_language: "en".into(),
            });
        })
        .await
    }

    #[tokio::test]
    async fn returns_feature_off_when_templates_disabled() {
        let api = TestApi::new().await;
        for (method, path, body) in [
            ("GET", PATH, None),
            ("GET", "/v1/apps/shop/templates/order", None),
            (
                "PUT",
                "/v1/apps/shop/templates/order",
                Some(json!({ "languages": { "en": { "title": "Hi" } } })),
            ),
            ("DELETE", "/v1/apps/shop/templates/order", None),
            (
                "POST",
                "/v1/apps/shop/templates/order/preview",
                Some(json!({ "language": "en", "variables": {} })),
            ),
            (
                "POST",
                "/v1/apps/shop/messages",
                Some(json!({
                    "to": { "user": "ann" },
                    "template": { "name": "order", "variables": {} },
                })),
            ),
            (
                "POST",
                "/v1/apps/shop/messages/preview",
                Some(json!({
                    "to": { "user": "ann" },
                    "template": { "name": "order", "variables": {} },
                })),
            ),
            (
                "POST",
                "/v1/apps/shop/campaigns",
                Some(json!({
                    "audience": "everyone",
                    "template": { "name": "order", "variables": {} },
                })),
            ),
            (
                "POST",
                "/v1/apps/shop/campaigns/preview",
                Some(json!({
                    "audience": "everyone",
                    "template": { "name": "order", "variables": {} },
                })),
            ),
        ] {
            let answer = match body {
                Some(body) => api.send_json(method, path, body).await,
                None => api.call(method, path).await,
            };
            assert_eq!(
                (answer.status, answer.code()),
                (StatusCode::CONFLICT, "feature_off"),
                "{method} {path}: {}",
                answer.body
            );
            assert!(
                answer.message().contains("apps.shop.templates"),
                "{method} {path}: {}",
                answer.message()
            );
        }
    }

    #[tokio::test]
    async fn manages_and_previews_templates() {
        let api = api_with_templates().await;

        let put = api
            .send_json(
                "PUT",
                "/v1/apps/shop/templates/order-shipped",
                json!({
                    "languages": {
                        "en": {
                            "title": "Order {{ order_id }} shipped",
                            "text": "Arrives in {{ days }} days."
                        },
                        "de": {
                            "title": "Bestellung {{ order_id }} versendet",
                            "text": "Kommt in {{ days }} Tagen."
                        }
                    }
                }),
            )
            .await;
        assert_eq!(put.status, StatusCode::OK, "{}", put.body);
        assert_eq!(put.body["name"], "order-shipped");
        assert_eq!(put.body["version"], 1);
        assert_eq!(put.body["variables"], json!(["days", "order_id"]));

        let listed = api.call("GET", PATH).await;
        assert_eq!(listed.status, StatusCode::OK);
        assert_eq!(listed.body["templates"].as_array().unwrap().len(), 1);

        let fetched = api
            .call("GET", "/v1/apps/shop/templates/order-shipped")
            .await;
        assert_eq!(fetched.status, StatusCode::OK);
        assert_eq!(fetched.body["version"], 1);

        // Preview with subtag fallback de-CH -> de.
        let preview = api
            .send_json(
                "POST",
                "/v1/apps/shop/templates/order-shipped/preview",
                json!({
                    "language": "de-CH",
                    "variables": { "order_id": "1042", "days": 2 }
                }),
            )
            .await;
        assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
        assert_eq!(
            preview.body,
            json!({
                "language": "de",
                "title": "Bestellung 1042 versendet",
                "text": "Kommt in 2 Tagen."
            })
        );

        // Preview with unknown language falls back to en.
        let fallback = api
            .send_json(
                "POST",
                "/v1/apps/shop/templates/order-shipped/preview",
                json!({
                    "language": "fr",
                    "variables": { "order_id": "1042", "days": 2 }
                }),
            )
            .await;
        assert_eq!(fallback.status, StatusCode::OK);
        assert_eq!(fallback.body["language"], "en");
        assert_eq!(fallback.body["title"], "Order 1042 shipped");

        // Missing variable -> 422 missing_variable.
        let missing = api
            .send_json(
                "POST",
                "/v1/apps/shop/templates/order-shipped/preview",
                json!({ "language": "en", "variables": { "order_id": "1042" } }),
            )
            .await;
        assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(missing.code(), "missing_variable");

        // Update bumps version.
        let updated = api
            .send_json(
                "PUT",
                "/v1/apps/shop/templates/order-shipped",
                json!({
                    "languages": {
                        "en": { "title": "Updated {{ order_id }}" }
                    }
                }),
            )
            .await;
        assert_eq!(updated.status, StatusCode::OK);
        assert_eq!(updated.body["version"], 2);
        assert_eq!(updated.body["variables"], json!(["order_id"]));

        // Delete -> 204, second delete -> 404.
        assert_eq!(
            api.call("DELETE", "/v1/apps/shop/templates/order-shipped")
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            api.call("DELETE", "/v1/apps/shop/templates/order-shipped")
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn sends_and_previews_messages_and_campaigns_with_templates() {
        let api = api_with_templates().await;
        assert_eq!(
            api.send_json(
                "PUT",
                "/v1/apps/shop/users/ann/devices/phone",
                json!({
                    "platform": "ios",
                    "address": { "apns": { "token": "aa11", "environment": "production" } },
                    "language": "de-CH",
                }),
            )
            .await
            .status,
            StatusCode::CREATED
        );
        assert_eq!(
            api.send_json(
                "PUT",
                "/v1/apps/shop/templates/order",
                json!({
                    "languages": {
                        "en": { "title": "Order {{ id }}", "text": "Ready" },
                        "de": { "title": "Bestellung {{ id }}", "text": "Bereit" }
                    }
                }),
            )
            .await
            .status,
            StatusCode::OK
        );

        // Preview resolves de-CH -> de in APNs payload!
        let preview = api
            .send_json(
                "POST",
                "/v1/apps/shop/messages/preview",
                json!({
                    "to": { "user": "ann" },
                    "template": { "name": "order", "variables": { "id": 77 } }
                }),
            )
            .await;
        assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
        assert_eq!(preview.body["counts"]["send"], 1);
        assert_eq!(
            preview.body["payloads"][0]["body"]["aps"]["alert"]["title"],
            "Bestellung 77"
        );

        // Combining template with inline title/text -> 422.
        let combined = api
            .send_json(
                "POST",
                "/v1/apps/shop/messages",
                json!({
                    "to": { "user": "ann" },
                    "title": "Inline",
                    "template": { "name": "order", "variables": { "id": 77 } }
                }),
            )
            .await;
        assert_eq!(combined.status, StatusCode::UNPROCESSABLE_ENTITY);

        // Missing template -> 404.
        let missing = api
            .send_json(
                "POST",
                "/v1/apps/shop/messages",
                json!({
                    "to": { "user": "ann" },
                    "template": { "name": "unknown", "variables": {} }
                }),
            )
            .await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);

        // Batch with template succeeds.
        let batch = api
            .send_json(
                "POST",
                "/v1/apps/shop/messages/batch",
                json!({
                    "messages": [
                        { "to": { "user": "ann" }, "template": { "name": "order", "variables": { "id": 1 } } },
                        { "to": { "user": "ann" }, "title": "Plain" }
                    ]
                }),
            )
            .await;
        assert_eq!(batch.status, StatusCode::ACCEPTED, "{}", batch.body);

        // Campaign preview and create with template succeed.
        let cmp_preview = api
            .send_json(
                "POST",
                "/v1/apps/shop/campaigns/preview",
                json!({
                    "audience": "everyone",
                    "template": { "name": "order", "variables": { "id": 99 } }
                }),
            )
            .await;
        assert_eq!(cmp_preview.status, StatusCode::OK, "{}", cmp_preview.body);
        assert_eq!(
            cmp_preview.body["payloads"][0]["body"]["aps"]["alert"]["title"],
            "Bestellung 99"
        );

        let cmp = api
            .send_json(
                "POST",
                "/v1/apps/shop/campaigns",
                json!({
                    "audience": "everyone",
                    "template": { "name": "order", "variables": { "id": 99 } }
                }),
            )
            .await;
        assert_eq!(cmp.status, StatusCode::ACCEPTED, "{}", cmp.body);
    }

    #[tokio::test]
    async fn enforces_template_permissions() {
        let read_only = TestApi::with(|config| {
            let app = config.apps.get_mut(APP).unwrap();
            Arc::get_mut(app).unwrap().templates = Some(TemplatesConfig {
                fallback_language: "en".into(),
            });
            config.api_keys[0].permissions = [Permission::ContentRead].into();
        })
        .await;
        assert_eq!(read_only.call("GET", PATH).await.status, StatusCode::OK);
        assert_eq!(
            read_only
                .send_json(
                    "PUT",
                    "/v1/apps/shop/templates/welcome",
                    json!({ "languages": { "en": { "title": "Hi" } } }),
                )
                .await
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            read_only
                .call("DELETE", "/v1/apps/shop/templates/welcome")
                .await
                .status,
            StatusCode::FORBIDDEN
        );
    }
}
