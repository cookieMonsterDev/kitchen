//! Statement cost checks for `tracking` (Phase 4A).
//!
//! Turning on `[<app>.tracking]` adds ZERO database statements to the sending path, and reporting
//! tracking events executes a fixed O(1) number of SQL statements per batch.

use serde_json::json;

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of_feature,
    support::{ANN, Feature, message_to},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracking_adds_zero_statements_on_the_sending_path() {
    let stmts = cost_of_feature(Feature::Tracking, 1, |api| async move {
        api.post("/v1/apps/shop/messages", &message_to(ANN))
            .await
            .expect(202);
    })
    .await;

    let tracking_queries = stmts
        .iter()
        .filter(|stmt| stmt.contains("campaign_tracking"))
        .count();
    assert_eq!(tracking_queries, 0, "{stmts:#?}");
    assert!(
        stmts.len() <= STATEMENTS_OF_ONE_MESSAGE,
        "tracking must add 0 statements when sending, got {}:\n{stmts:#?}",
        stmts.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracking_off_reads_no_campaign_tracking_table() {
    let stmts = cost_of_feature(Feature::Templates, 0, |api| async move {
        let created = api
            .post(
                "/v1/apps/shop/campaigns",
                &json!({
                    "audience": "everyone",
                    "title": "Off check",
                    "text": "No tracking queries",
                }),
            )
            .await
            .expect(202);
        let id = created["id"].as_str().unwrap();
        api.get(&format!("/v1/apps/shop/campaigns/{id}"))
            .await
            .expect(200);
    })
    .await;

    let reads = stmts
        .iter()
        .filter(|stmt| stmt.contains("campaign_tracking"))
        .count();
    assert_eq!(
        reads, 0,
        "campaign_tracking must never be queried when tracking is off:\n{stmts:#?}"
    );
}
