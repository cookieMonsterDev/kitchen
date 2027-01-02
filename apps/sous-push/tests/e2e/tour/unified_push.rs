//! Feature tour hook for `unified_push`.

use serde_json::json;

use crate::{
    sim::behaviour::Service,
    support::{ANN, client_token, device_path, message_to},
};

use super::TourContext;

pub async fn when_on(ctx: &TourContext<'_>) {
    let before = ctx.providers.accepted(Service::WebPush).len();
    ctx.api
        .register(ANN, "tour-up", &ctx.providers.unified_push(5901))
        .await;
    let id = ctx.api.send(&message_to(ANN)).await;
    ctx.providers.wait_for(Service::WebPush, before + 1).await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let message = ctx
        .api
        .put(
            &device_path(ANN, "tour-up-off"),
            &ctx.providers.unified_push(5902),
        )
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.unified_push"), "{message}");

    let client = ctx.api.with_token(&client_token(ANN, json!({})));
    let confirm_msg = client
        .post(
            "/v1/client/devices/tour-up-off/confirm",
            &json!({ "code": "abc" }),
        )
        .await
        .refused(409, "feature_off");
    assert!(
        confirm_msg.contains("apps.shop.unified_push"),
        "{confirm_msg}"
    );
}
