//! Feature tour hook for `hms`.

use crate::{
    sim::behaviour::Service,
    support::{ANN, device_path, hms_device, message_to},
};

use super::TourContext;

pub async fn when_on(ctx: &TourContext<'_>) {
    let before = ctx.providers.accepted(Service::Hms).len();
    ctx.api.register(ANN, "tour-hms", &hms_device(501)).await;
    let id = ctx.api.send(&message_to(ANN)).await;
    ctx.providers.wait_for(Service::Hms, before + 1).await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let message = ctx
        .api
        .put(&device_path(ANN, "tour-hms-off"), &hms_device(502))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.hms"), "{message}");
}
