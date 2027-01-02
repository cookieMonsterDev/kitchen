//! Statement cost check for `quiet_hours` and preferences (Phase 3D).
//!
//! Section 7.1:
//! - Plain messages without a toggleable category MUST NOT query `users`.
//! - Quiet hours adds zero statements on the sending path (device `time_zone` comes from `LOAD`).
//! - A message with a toggleable category adds at most 1 batched `LOAD_USERS` query per chunk.

use serde_json::json;

use crate::{
    STATEMENTS_OF_ONE_MESSAGE, cost_of_feature,
    support::{ANN, Feature, message_to, with},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quiet_hours_and_plain_message_add_no_users_query() {
    // Urgent message skips quiet hours and has no category -> zero `users` queries, same 7
    // statements as a plain message.
    let stmts = cost_of_feature(Feature::QuietHours, 1, |api| async move {
        api.post(
            "/v1/apps/shop/messages",
            &with(message_to(ANN), json!({ "urgency": "urgent" })),
        )
        .await
        .expect(202);
    })
    .await;

    let user_reads = stmts
        .iter()
        .filter(|stmt| stmt.contains("FROM") && stmt.contains("users"))
        .count();
    assert_eq!(user_reads, 0, "{stmts:#?}");
    assert!(
        stmts.len() <= STATEMENTS_OF_ONE_MESSAGE,
        "too many statements for plain send with quiet_hours on: {}\n{stmts:#?}",
        stmts.len()
    );
}
