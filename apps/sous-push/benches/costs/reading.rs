//! What `clear_everywhere` costs: one read of the users of a message, and two writes for a report.

use serde_json::json;

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of_feature,
    support::{ANN, Feature, message_to, user_path},
};

async fn cost_of(reads_before: bool) -> Vec<String> {
    cost_of_feature(Feature::ClearEverywhere, 1, |api| async move {
        if reads_before {
            // Nothing was sent with this key, so there is no silent update.
            let path = format!("{}/read", user_path(ANN));
            let report = json!({ "replace_key": "never-sent" });
            api.post(&path, &report).await.expect(200);
        }
        let message = message_to(ANN);
        let answer = api.post("/v1/apps/shop/messages", &message).await;
        answer.expect(202);
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_everywhere_costs_a_read_for_each_batch_of_messages() {
    let plain = cost_of(false).await;
    assert!(plain.len() <= STATEMENTS_OF_ONE_MESSAGE + 1, "{plain:#?}");
    // The message that clears costs the same.
    let after_report = cost_of(true).await;
    let count = STATEMENTS_OF_ONE_MESSAGE + 1 + 2;
    assert!(after_report.len() <= count, "{after_report:#?}");
}
