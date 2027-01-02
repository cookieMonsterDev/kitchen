//! Feature tour hook for `templates`.

use serde_json::json;

use super::TourContext;
use crate::support::{ANN, CONTENT_MARKER};

pub async fn when_on(ctx: &TourContext<'_>) {
    let created = ctx
        .api
        .put(
            "/v1/apps/shop/templates/tour-welcome",
            &json!({
                "languages": {
                    "en": {
                        "title": format!("Hello {{{{ name }}}} {CONTENT_MARKER}"),
                        "text": "Welcome aboard."
                    },
                    "de": {
                        "title": format!("Hallo {{{{ name }}}} {CONTENT_MARKER}"),
                        "text": "Willkommen."
                    }
                }
            }),
        )
        .await
        .expect(200);
    assert_eq!(created["version"], 1);
    assert_eq!(created["variables"], json!(["name"]));

    let rendered = ctx
        .api
        .post(
            "/v1/apps/shop/templates/tour-welcome/preview",
            &json!({ "language": "de-CH", "variables": { "name": "Ann" } }),
        )
        .await
        .expect(200);
    assert_eq!(rendered["language"], "de");
    assert_eq!(rendered["title"], format!("Hallo Ann {CONTENT_MARKER}"));

    let preview = ctx
        .api
        .preview(&json!({
            "to": { "user": ANN },
            "template": { "name": "tour-welcome", "variables": { "name": "Ann" } }
        }))
        .await;
    assert_eq!(preview["counts"]["send"], 1);

    let id = ctx
        .api
        .send(&json!({
            "to": { "user": ANN },
            "template": { "name": "tour-welcome", "variables": { "name": "Ann" } }
        }))
        .await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    ctx.api
        .delete("/v1/apps/shop/templates/tour-welcome")
        .await
        .expect(204);
}

pub async fn when_off(ctx: &TourContext<'_>) {
    for (answer, label) in [
        (
            ctx.api.get("/v1/apps/shop/templates").await,
            "GET /templates",
        ),
        (
            ctx.api
                .put(
                    "/v1/apps/shop/templates/t",
                    &json!({ "languages": { "en": { "title": "Hi" } } }),
                )
                .await,
            "PUT /templates/t",
        ),
        (
            ctx.api.get("/v1/apps/shop/templates/t").await,
            "GET /templates/t",
        ),
        (
            ctx.api.delete("/v1/apps/shop/templates/t").await,
            "DELETE /templates/t",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/templates/t/preview",
                    &json!({ "language": "en", "variables": {} }),
                )
                .await,
            "POST /templates/t/preview",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/messages",
                    &json!({ "to": { "user": ANN }, "template": { "name": "t", "variables": {} } }),
                )
                .await,
            "POST /messages with template",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/messages/preview",
                    &json!({ "to": { "user": ANN }, "template": { "name": "t", "variables": {} } }),
                )
                .await,
            "POST /messages/preview with template",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/campaigns",
                    &json!({ "audience": "everyone", "template": { "name": "t", "variables": {} } }),
                )
                .await,
            "POST /campaigns with template",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/campaigns/preview",
                    &json!({ "audience": "everyone", "template": { "name": "t", "variables": {} } }),
                )
                .await,
            "POST /campaigns/preview with template",
        ),
    ] {
        let message = answer.refused(409, "feature_off");
        assert!(
            message.contains("apps.shop.templates"),
            "{label}: {message}"
        );
    }
}
