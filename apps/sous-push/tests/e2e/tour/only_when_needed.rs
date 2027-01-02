//! Feature tour hook for `only_when_needed`.

use serde_json::json;

use super::TourContext;
use crate::support::{ANN, message_to, user_path, with};

pub async fn when_on(ctx: &TourContext<'_>) {
    let status = format!("{}/status", user_path(ANN));
    let asked = with(
        message_to(ANN),
        json!({ "only_when_needed": true, "urgency": "urgent" }),
    );
    let answer = ctx.api.put(&status, &json!({ "online": true })).await;
    answer.expect(204);
    let delivery = ctx.api.deliver(&asked).await;
    assert_eq!(delivery["reason"]["code"], "user_online");

    let answer = ctx.api.put(&status, &json!({ "online": false })).await;
    answer.expect(204);
    let finished = ctx.api.finished(&ctx.api.send(&asked).await).await;
    assert_eq!(finished["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let asked = with(message_to(ANN), json!({ "only_when_needed": true }));
    let answer = ctx.api.post("/v1/apps/shop/messages", &asked).await;
    let message = answer.refused(409, "feature_off");
    assert!(message.contains("only_when_needed"), "{message}");
    let status = format!("{}/status", user_path(ANN));
    let answer = ctx.api.put(&status, &json!({ "online": true })).await;
    answer.refused(409, "feature_off");
}
