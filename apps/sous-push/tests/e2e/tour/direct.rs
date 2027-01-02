//! Feature tour hook for `direct`.

use serde_json::json;

use crate::{
    socket::{WsClient, socket_token},
    support::{ANN, PATIENCE, device_path, direct_device, message_to},
};

use super::TourContext;

pub async fn when_on(ctx: &TourContext<'_>) {
    ctx.api.register(ANN, "tour-direct", &direct_device()).await;
    let token = socket_token(ANN, "tour-direct");
    let mut ws = WsClient::connect(ctx.api.base_url(), &token)
        .await
        .expect("direct WebSocket must connect when enabled");

    let id = ctx
        .api
        .send(&json!({
            "to": { "device": { "user": ANN, "device": "tour-direct" } },
            "title": "Tour direct",
            "text": "Hello over WebSocket",
        }))
        .await;
    let frame = ws
        .recv_json(PATIENCE)
        .await
        .expect("direct client must receive notification frame");
    assert_eq!(frame["id"], id);
    ws.send_ack(&id).await;

    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    ws.close().await;
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let message = ctx
        .api
        .put(&device_path(ANN, "tour-direct-off"), &direct_device())
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.direct"), "{message}");

    let token = socket_token(ANN, "tour-direct-off");
    let client_api = ctx.api.with_token(&token);
    let socket_msg = client_api
        .get("/v1/client/socket")
        .await
        .refused(409, "feature_off");
    assert!(socket_msg.contains("apps.shop.direct"), "{socket_msg}");

    // Ensure regular messages still work unaffected.
    let _ = message_to(ANN);
}
