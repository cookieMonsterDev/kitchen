//! Statement cost check for `templates` (Phase 3A).
//!
//! Templates are rendered at accept time into `Content.extras.translations`, so the sending path
//! runs zero extra database queries against `templates` (and a batch referencing the same template
//! looks it up once at accept time).

use serde_json::json;

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of_feature,
    support::{ANN, Feature},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn template_message_adds_no_statements_on_the_sending_path() {
    let stmts = cost_of_feature(Feature::Templates, 1, |api| async move {
        api.put(
            "/v1/apps/shop/templates/order",
            &json!({
                "languages": {
                    "en": { "title": "Order {{ id }}", "text": "Ready" },
                    "de": { "title": "Bestellung {{ id }}", "text": "Bereit" }
                }
            }),
        )
        .await
        .expect(200);
        api.post(
            "/v1/apps/shop/messages",
            &json!({
                "to": { "user": ANN },
                "template": { "name": "order", "variables": { "id": "42" } }
            }),
        )
        .await
        .expect(202);
    })
    .await;

    // 1 INSERT/UPSERT for PUT /templates + 1 SELECT at accept + at most STATEMENTS_OF_ONE_MESSAGE.
    let template_selects = stmts
        .iter()
        .filter(|stmt| stmt.starts_with("SELECT") && stmt.contains("templates"))
        .count();
    assert_eq!(template_selects, 1, "{stmts:#?}");
    assert!(
        stmts.len() <= STATEMENTS_OF_ONE_MESSAGE + 2,
        "too many statements for template send: {}\n{stmts:#?}",
        stmts.len()
    );
}
