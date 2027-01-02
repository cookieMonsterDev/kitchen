//! Feature tour hook for `wns`.

use crate::{
    sim::behaviour::Service,
    support::{ANN, device_path, message_to, wns_device},
};

use super::TourContext;

pub async fn when_on(ctx: &TourContext<'_>) {
    let before = ctx.providers.accepted(Service::Wns).len();
    ctx.api.register(ANN, "tour-wns", &wns_device(701)).await;
    let id = ctx.api.send(&message_to(ANN)).await;
    ctx.providers.wait_for(Service::Wns, before + 1).await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let message = ctx
        .api
        .put(&device_path(ANN, "tour-wns-off"), &wns_device(702))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.wns"), "{message}");
}
