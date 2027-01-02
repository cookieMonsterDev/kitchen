//! Statement cost check for `limits` (Phase 3E).
//!
//! Section 7.1: frequency limits add at most 1 batched `COUNT_USERS` statement per chunk.

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of_feature,
    support::{ANN, Feature, message_to},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frequency_limits_add_at_most_one_counter_statement() {
    let stmts = cost_of_feature(Feature::Limits, 1, |api| async move {
        api.post("/v1/apps/shop/messages", &message_to(ANN))
            .await
            .expect(202);
    })
    .await;

    let counter_writes = stmts
        .iter()
        .filter(|stmt| stmt.contains("user_counters"))
        .count();
    assert_eq!(counter_writes, 1, "{stmts:#?}");
    assert!(
        stmts.len() <= STATEMENTS_OF_ONE_MESSAGE + 1,
        "too many statements for limited send: {}\n{stmts:#?}",
        stmts.len()
    );
}
