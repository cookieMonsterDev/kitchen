//! Feature tour hook for `ubuntu_touch`.

use crate::{
    sim::behaviour::Service,
    support::{ANN, device_path, message_to, ubuntu_touch_device},
};

use super::TourContext;

pub async fn when_on(ctx: &TourContext<'_>) {
    let before = ctx.providers.accepted(Service::UbuntuTouch).len();
    ctx.api
        .register(ANN, "tour-ut", &ubuntu_touch_device(601))
        .await;
    let id = ctx.api.send(&message_to(ANN)).await;
    ctx.providers
        .wait_for(Service::UbuntuTouch, before + 1)
        .await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let message = ctx
        .api
        .put(&device_path(ANN, "tour-ut-off"), &ubuntu_touch_device(602))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.ubuntu_touch"), "{message}");
}
