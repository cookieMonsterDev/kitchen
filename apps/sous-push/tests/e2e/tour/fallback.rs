//! Feature tour hook for `fallback`.

use serde_json::json;

use super::TourContext;
use crate::support::{ANN, message_to, with};

pub async fn when_on(ctx: &TourContext<'_>) {
    let nobody = "tour-nobody-user-marker";
    let message = with(message_to(nobody), json!({ "fallback_after": 60 }));
    let id = ctx.api.send(&message).await;
    let event = ctx.receiver.event_of(&id, "message.fallback").await;
    assert_eq!(event["user"], nobody);
    assert_eq!(event["reason"], "no_device");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let message = with(message_to(ANN), json!({ "fallback_after": 60 }));
    let answer = ctx.api.post("/v1/apps/shop/messages", &message).await;
    let message = answer.refused(409, "feature_off");
    assert!(message.contains("fallback"), "{message}");
}
