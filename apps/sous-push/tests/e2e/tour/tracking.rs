//! Feature tour hook for `tracking` (Phase 4A).

use serde_json::{Value, json};

use super::TourContext;
use crate::{
    sim::behaviour::Service,
    support::{ANN, eventually, message_path, message_to, text},
};

pub async fn when_on(ctx: &TourContext<'_>) {
    let before = ctx.providers.accepted(Service::Apns).len();
    let id = ctx.api.send(&message_to(ANN)).await;
    ctx.providers.wait_for(Service::Apns, before + 1).await;
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let accepted = ctx.providers.accepted(Service::Apns);
    let pushed = accepted
        .iter()
        .rev()
        .find(|req| req.content["sous_push"]["id"] == id)
        .expect("APNs push with tracking token");
    let token = text(&pushed.content["sous_push"]["token"]).to_owned();
    assert_eq!(token.len(), 48);

    // Public unauthenticated client tracking endpoint.
    let res = ctx
        .api
        .post(
            "/v1/client/track",
            &json!({
                "events": [
                    { "token": token, "event": "delivered", "at": "2026-12-29T10:00:05Z" },
                    { "token": token, "event": "opened", "at": "2026-12-29T10:00:10Z" },
                ]
            }),
        )
        .await;
    res.expect(204);

    let deliveries = ctx
        .api
        .get(&format!("{}/deliveries", message_path(&id)))
        .await
        .expect(200);
    assert!(deliveries.get("tracking").is_none(), "{deliveries}");
    assert_eq!(
        deliveries["deliveries"][0]["delivered_at"],
        "2026-12-29T10:00:05Z"
    );
    assert_eq!(
        deliveries["deliveries"][0]["opened_at"],
        "2026-12-29T10:00:10Z"
    );

    eventually("tour message.opened webhook", async || {
        ctx.receiver
            .events("message.opened")
            .into_iter()
            .find(|ev| ev["data"]["id"] == id)
    })
    .await;
}

pub async fn when_off(ctx: &TourContext<'_>) {
    let answer = ctx
        .api
        .post(
            "/v1/client/track",
            &json!({
                "events": [{ "token": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "event": "opened" }]
            }),
        )
        .await;
    let message = answer.refused(409, "feature_off");
    assert!(message.contains("tracking"), "{message}");

    // Deliveries endpoint explicitly reports `"tracking": "unknown"` when off.
    let id = ctx.api.send(&message_to(ANN)).await;
    let _ = ctx.api.finished(&id).await;
    let deliveries = ctx
        .api
        .get(&format!("{}/deliveries", message_path(&id)))
        .await
        .expect(200);
    assert_eq!(deliveries["tracking"], "unknown");
    assert_eq!(deliveries["deliveries"][0]["delivered_at"], Value::Null);
    assert_eq!(deliveries["deliveries"][0]["opened_at"], Value::Null);
}
