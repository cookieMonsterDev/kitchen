//! Statement cost check for `grouping` (Phase 3E).
//!
//! Section 7.1:
//! - A plain message without `group` adds zero `user_counters` statements even when grouping is on.
//! - A grouped message adds 1 batched `COUNT_USERS` statement (plus 1 `replace_older` lookup for
//!   the group's deterministic replace key).

use serde_json::json;

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of_feature,
    support::{ANN, Feature, message_to, with},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grouping_adds_no_counter_statement_for_plain_messages_and_one_for_grouped() {
    // Plain message (no `group`): zero `user_counters` statements.
    let plain = cost_of_feature(Feature::Grouping, 1, |api| async move {
        api.post("/v1/apps/shop/messages", &message_to(ANN))
            .await
            .expect(202);
    })
    .await;
    assert_eq!(
        plain
            .iter()
            .filter(|stmt| stmt.contains("user_counters"))
            .count(),
        0,
        "{plain:#?}"
    );
    assert!(
        plain.len() <= STATEMENTS_OF_ONE_MESSAGE,
        "plain message with grouping on ran {} statements\n{plain:#?}",
        plain.len()
    );

    // Grouped message (fresh window): 1 `user_counters` upsert.
    let grouped = cost_of_feature(Feature::Grouping, 1, |api| async move {
        api.post(
            "/v1/apps/shop/messages",
            &with(message_to(ANN), json!({ "group": "cost-chat" })),
        )
        .await
        .expect(202);
    })
    .await;
    let counter_writes = grouped
        .iter()
        .filter(|stmt| stmt.contains("user_counters"))
        .count();
    assert_eq!(counter_writes, 1, "{grouped:#?}");
}
