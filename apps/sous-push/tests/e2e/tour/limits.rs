//! Feature tour hook for `limits`.

use super::TourContext;
use crate::support::{ANN, message_to};

pub async fn when_on(ctx: &TourContext<'_>) {
    let preview = ctx.api.preview(&message_to(ANN)).await;
    assert_eq!(preview["counts"]["send"], 1);
    let delivery = ctx.api.deliver(&message_to(ANN)).await;
    assert_eq!(delivery["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    // Frequency limits has no dedicated endpoint; with it off, preview never reports limit_reached.
    let preview = ctx.api.preview(&message_to(ANN)).await;
    assert_eq!(preview["counts"]["send"], 1);
    assert!(preview["counts"]["reasons"]["limit_reached"].is_null());
}
