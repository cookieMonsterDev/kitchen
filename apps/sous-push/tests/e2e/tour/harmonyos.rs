//! Feature tour hook for `harmonyos`.

use jiff::Timestamp;
use reqwest::Method;
use serde_json::json;

use crate::{
    sim::{
        behaviour::Service,
        credentials::{HARMONYOS_RECEIPT_USER, harmonyos_receipt_key},
        harmonyos::{receipt_body, receipt_signature},
    },
    support::{ANN, device_path, harmonyos_device, harmonyos_token, message_to},
};

use super::TourContext;

const RECEIPTS_PATH: &str = "/v1/apps/shop/huawei-receipts";

pub async fn when_on(ctx: &TourContext<'_>) {
    let before = ctx.providers.accepted(Service::Harmonyos).len();
    ctx.api
        .register(ANN, "tour-harmonyos", &harmonyos_device(601))
        .await;
    let id = ctx.api.send(&message_to(ANN)).await;
    ctx.providers.wait_for(Service::Harmonyos, before + 1).await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let now_ms = Timestamp::now().as_millisecond();
    let sig = receipt_signature(
        &harmonyos_receipt_key(),
        HARMONYOS_RECEIPT_USER,
        now_ms,
        "t1",
    );
    let body = receipt_body(&[(&harmonyos_token(601), 0, now_ms)]);
    let ok = ctx
        .api
        .call(
            Method::POST,
            RECEIPTS_PATH,
            &[("x-huawei-callback-id", &sig)],
            Some(body.to_string()),
        )
        .await
        .expect(200);
    assert_eq!(ok, json!({ "code": "0", "message": "success" }));
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let message = ctx
        .api
        .put(
            &device_path(ANN, "tour-harmonyos-off"),
            &harmonyos_device(602),
        )
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.harmonyos"), "{message}");

    let message = ctx
        .api
        .post(RECEIPTS_PATH, &json!({ "statuses": [] }))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.harmonyos"), "{message}");
}
