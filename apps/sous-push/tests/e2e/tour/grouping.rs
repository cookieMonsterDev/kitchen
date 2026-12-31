//! Feature tour hook for `grouping`.

use serde_json::json;

use super::TourContext;
use crate::support::{ANN, message_to, with};

pub async fn when_on(ctx: &TourContext<'_>) {
    let grouped = with(message_to(ANN), json!({ "group": "tour-chat" }));
    let preview = ctx.api.preview(&grouped).await;
    assert_eq!(preview["counts"]["send"], 1);
    let delivery = ctx.api.deliver(&grouped).await;
    assert_eq!(delivery["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let grouped = with(message_to(ANN), json!({ "group": "tour-chat" }));
    for (path, label) in [
        ("/v1/apps/shop/messages", "POST /messages with group"),
        (
            "/v1/apps/shop/messages/preview",
            "POST /messages/preview with group",
        ),
    ] {
        let message = ctx
            .api
            .post(path, &grouped)
            .await
            .refused(409, "feature_off");
        assert!(message.contains("apps.shop.grouping"), "{label}: {message}");
    }
}
