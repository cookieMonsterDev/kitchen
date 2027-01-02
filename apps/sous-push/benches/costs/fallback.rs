//! What `fallback` costs: one statement for all messages with `fallback_after` that end together.

use serde_json::json;

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of_feature,
    support::{ANN, Feature, message_to, with},
};

async fn cost_of(fields: serde_json::Value) -> Vec<String> {
    cost_of_feature(Feature::Fallback, 1, |api| async move {
        let message = with(message_to(ANN), fields);
        let answer = api.post("/v1/apps/shop/messages", &message).await;
        answer.expect(202);
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_costs_a_statement_only_for_messages_that_ask_for_it() {
    let plain = cost_of(json!({})).await;
    assert!(plain.len() <= STATEMENTS_OF_ONE_MESSAGE, "{plain:#?}");
    let asked = cost_of(json!({ "fallback_after": 300 })).await;
    assert!(asked.len() <= STATEMENTS_OF_ONE_MESSAGE + 1, "{asked:#?}");
}
