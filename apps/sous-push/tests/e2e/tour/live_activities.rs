//! Feature tour hook for `live_activities`.

use serde_json::json;

use super::TourContext;
use crate::support::{ANN, text};

pub async fn when_on(ctx: &TourContext<'_>) {
    // Create a broadcast channel, update it, and delete it to prove Live Activities work end to end.
    let created = ctx
        .api
        .post(
            "/v1/apps/shop/activity-channels",
            &json!({ "name": "tour-channel", "stores": 0 }),
        )
        .await
        .expect(201);
    assert_eq!(created["name"], "tour-channel");

    let preview = ctx
        .api
        .post(
            "/v1/apps/shop/activities/tour-channel/updates/preview",
            &json!({ "state": { "step": 1 } }),
        )
        .await
        .expect(200);
    assert_eq!(preview["counts"]["send"], 1);

    let id = text(
        &ctx.api
            .post(
                "/v1/apps/shop/activities/tour-channel/updates",
                &json!({ "state": { "step": 1 } }),
            )
            .await
            .expect(202)["id"],
    )
    .to_owned();
    let finished = ctx.api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    ctx.api
        .delete("/v1/apps/shop/activity-channels/tour-channel")
        .await
        .expect(204);
}

pub async fn when_off(ctx: &TourContext<'_>) {
    for (answer, label) in [
        (
            ctx.api
                .post(
                    "/v1/apps/shop/activities",
                    &json!({
                        "to": { "user": ANN },
                        "kind": "DeliveryAttributes",
                        "name": "order-1",
                        "attributes": {},
                        "state": { "step": 1 }
                    }),
                )
                .await,
            "POST /activities",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/activities/order-1/updates",
                    &json!({ "state": { "step": 2 } }),
                )
                .await,
            "POST /activities/order-1/updates",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/activities/order-1/end",
                    &json!({ "state": { "step": 3 } }),
                )
                .await,
            "POST /activities/order-1/end",
        ),
        (
            ctx.api.get("/v1/apps/shop/activity-channels").await,
            "GET /activity-channels",
        ),
        (
            ctx.api
                .post(
                    "/v1/apps/shop/activity-channels",
                    &json!({ "name": "tour-ch", "stores": 0 }),
                )
                .await,
            "POST /activity-channels",
        ),
        (
            ctx.api
                .delete("/v1/apps/shop/activity-channels/tour-ch")
                .await,
            "DELETE /activity-channels/tour-ch",
        ),
    ] {
        let message = answer.refused(409, "feature_off");
        assert!(
            message.contains("apps.shop.live_activities"),
            "{label}: {message}"
        );
    }
}
