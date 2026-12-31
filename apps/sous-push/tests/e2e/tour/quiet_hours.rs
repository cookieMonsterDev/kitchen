//! Feature tour hook for `quiet_hours`.

use serde_json::json;

use super::TourContext;
use crate::support::{ANN, message_to, with};

pub async fn when_on(ctx: &TourContext<'_>) {
    // Urgent messages always bypass quiet hours regardless of the clock.
    let urgent = with(message_to(ANN), json!({ "urgency": "urgent" }));
    let preview = ctx.api.preview(&urgent).await;
    assert_eq!(preview["counts"]["send"], 1);
    let delivery = ctx.api.deliver(&urgent).await;
    assert_eq!(delivery["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    // Quiet hours has no dedicated endpoint; with it off, a normal message is never delayed by
    // quiet hours even during 22:00-07:00.
    let preview = ctx.api.preview(&message_to(ANN)).await;
    assert_eq!(preview["counts"]["send"], 1);
    assert!(preview["counts"]["reasons"]["quiet_hours"].is_null());
}
