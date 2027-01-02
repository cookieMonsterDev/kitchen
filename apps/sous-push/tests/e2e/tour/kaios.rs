//! Feature tour hook for `kaios`.

use crate::{
    sim::behaviour::Service,
    support::{ANN, device_path, message_to},
};

use super::TourContext;

pub async fn when_on(ctx: &TourContext<'_>) {
    let before = ctx.providers.accepted(Service::WebPush).len();
    ctx.api
        .register(
            ANN,
            "tour-kaios",
            &ctx.providers.kaios(5911, Some("aesgcm")),
        )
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
            &device_path(ANN, "tour-kaios-off"),
            &ctx.providers.kaios(5912, Some("aesgcm")),
        )
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.kaios"), "{message}");
}
