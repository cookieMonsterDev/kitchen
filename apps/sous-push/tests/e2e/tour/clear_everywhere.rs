//! Feature tour hook for `clear_everywhere`.

use serde_json::json;

use super::TourContext;
use crate::support::{ANN, message_to, text, user_path, with};

const KEY: &str = "tour-clear";

pub async fn when_on(ctx: &TourContext<'_>) {
    assert_eq!(cleared(ctx).await, 1);
    let id = ctx.api.send(&message_to(ANN)).await;
    assert_eq!(ctx.api.finished(&id).await["status"], "accepted");
    let pushes = ctx.providers.accepted_of(&id);
    let clears = pushes
        .iter()
        .filter_map(|push| push.content["sous_push"]["clear"].as_array());
    let ids: Vec<_> = clears.flatten().map(text).collect();
    assert!(ids.iter().any(|id| id.len() == 22), "{ids:?}");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    assert_eq!(cleared(ctx).await, 0);
}

/// What the report about a message that arrived says.
async fn cleared(ctx: &TourContext<'_>) -> u64 {
    let message = with(message_to(ANN), json!({ "replace_key": KEY }));
    let id = ctx.api.send(&message).await;
    ctx.api.finished(&id).await;
    let path = format!("{}/read", user_path(ANN));
    let report = json!({ "replace_key": KEY });
    let answer = ctx.api.post(&path, &report).await.expect(200);
    assert_eq!(answer["stopped"], 0);
    answer["cleared"].as_u64().unwrap()
}
