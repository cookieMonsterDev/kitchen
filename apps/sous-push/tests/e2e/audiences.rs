//! End-to-end tests for topics, segments, filter evaluation, and audience preview (Phase 2A).

use reqwest::Method;
use serde_json::json;

use crate::support::{
    ANN, BOB, android, client_token, eventually, ipad, start_server, user_path, with,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manages_topic_subscriptions_from_backend_and_client_tokens() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();

    api.register(ANN, "phone", &ipad(1)).await;
    api.register(ANN, "tablet", &ipad(2)).await;
    api.register(BOB, "phone", &android(1)).await;

    // Batch add with user-level and device-level entries.
    let batch = api
        .post(
            "/v1/apps/shop/topics/news/subscriptions",
            &json!({
                "add": [
                    { "user": ANN },
                    { "user": ANN, "device": "phone" },
                    { "user": BOB, "device": "phone" }
                ]
            }),
        )
        .await
        .expect(200);
    assert_eq!(batch, json!({ "added": 3, "removed": 0 }));

    // Re-adding is idempotent.
    let repeat = api
        .post(
            "/v1/apps/shop/topics/news/subscriptions",
            &json!({ "add": [{ "user": ANN }] }),
        )
        .await
        .expect(200);
    assert_eq!(repeat, json!({ "added": 0, "removed": 0 }));

    // Single PUT and GET user topics.
    api.call(
        Method::PUT,
        &format!("{}/topics/deals", user_path(ANN)),
        &[],
        None,
    )
    .await
    .expect(204);

    let topics = api
        .get(&format!("{}/topics", user_path(ANN)))
        .await
        .expect(200);
    assert_eq!(
        topics,
        json!({
            "topics": [
                { "topic": "deals" },
                { "topic": "news" },
                { "topic": "news", "device": "phone" },
            ]
        })
    );

    // Audience preview for topic deduplicates Ann's phone (subscribed both as user and device).
    let preview = api
        .post(
            "/v1/apps/shop/audiences/preview",
            &json!({ "topic": "news" }),
        )
        .await
        .expect(200);
    assert_eq!(
        preview,
        json!({
            "devices": 3,
            "users": 2,
            "by_provider": { "apns": 2, "fcm": 1 },
            "is_complete": true,
        })
    );

    // Client token without `topics` scope is refused with 403.
    let devices_only = server.api_with(&client_token(ANN, json!({ "can": ["devices"] })));
    devices_only
        .call(Method::PUT, "/v1/client/topics/releases", &[], None)
        .await
        .refused(403, "forbidden");

    // Device-bound client token subscribes only its own device of its own user.
    let ann_phone = server.api_with(&client_token(
        ANN,
        json!({ "can": ["topics"], "device": "phone" }),
    ));
    ann_phone
        .call(Method::PUT, "/v1/client/topics/releases", &[], None)
        .await
        .expect(204);

    let releases = api
        .post(
            "/v1/apps/shop/audiences/preview",
            &json!({ "topic": "releases" }),
        )
        .await
        .expect(200);
    assert_eq!(
        releases,
        json!({
            "devices": 1,
            "users": 1,
            "by_provider": { "apns": 1 },
            "is_complete": true,
        })
    );

    // Bob's client token cannot touch Ann's subscriptions.
    let bob_client = server.api_with(&client_token(BOB, json!({ "can": ["topics"] })));
    bob_client
        .call(Method::DELETE, "/v1/client/topics/releases", &[], None)
        .await
        .expect(204);
    let still_ann = api
        .post(
            "/v1/apps/shop/audiences/preview",
            &json!({ "topic": "releases" }),
        )
        .await
        .expect(200);
    assert_eq!(still_ann["devices"], 1);

    // Unsubscribe Ann via device-bound client token removes her subscription.
    ann_phone
        .call(Method::DELETE, "/v1/client/topics/releases", &[], None)
        .await
        .expect(204);
    let empty_releases = api
        .post(
            "/v1/apps/shop/audiences/preview",
            &json!({ "topic": "releases" }),
        )
        .await
        .expect(200);
    assert_eq!(empty_releases["devices"], 0);

    // Backend DELETE /users/{user}/topics/{topic} clears both user and device subscriptions.
    api.delete(&format!("{}/topics/news", user_path(ANN)))
        .await
        .expect(204);
    let after_delete = api
        .post(
            "/v1/apps/shop/audiences/preview",
            &json!({ "topic": "news" }),
        )
        .await
        .expect(200);
    assert_eq!(
        after_delete,
        json!({
            "devices": 1,
            "users": 1,
            "by_provider": { "fcm": 1 },
            "is_complete": true,
        })
    );

    // Batch limit (> 1,000) is refused with 422.
    let too_many: Vec<_> = (0..1_001)
        .map(|i| json!({ "user": format!("u-{i}") }))
        .collect();
    api.post(
        "/v1/apps/shop/topics/news/subscriptions",
        &json!({ "add": too_many }),
    )
    .await
    .refused(422, "invalid_request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manages_segments_and_previews_complex_filters() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();

    let ann_ios = with(
        ipad(1),
        json!({
            "language": "de-CH",
            "app_version": "3.10.0",
            "attributes": { "plan": "pro", "seats": 5, "beta": true }
        }),
    );
    let ann_old = with(
        ipad(2),
        json!({
            "language": "de-DE",
            "app_version": "dev-build",
            "attributes": { "plan": "free" }
        }),
    );
    let bob_android = with(
        android(1),
        json!({
            "language": "en-US",
            "app_version": "3.2.0",
            "attributes": { "plan": "pro", "seats": 1 }
        }),
    );
    api.register(ANN, "phone", &ann_ios).await;
    api.register(ANN, "old-ipad", &ann_old).await;
    api.register(BOB, "phone", &bob_android).await;

    // Create a segment.
    let created = api
        .put(
            "/v1/apps/shop/segments/german-pro",
            &json!({
                "filter": {
                    "all": [
                        { "platform": ["ios"] },
                        { "language": "de" },
                        { "app_version": { "at_least": "3.2" } },
                        { "active_within_days": 7 },
                        { "attribute": "plan", "is": "pro" },
                        { "attribute": "seats", "at_least": 3 }
                    ]
                }
            }),
        )
        .await
        .expect(200);
    assert_eq!(created["name"], "german-pro");

    // List and get segment.
    let listed = api.get("/v1/apps/shop/segments").await.expect(200);
    assert_eq!(listed["segments"].as_array().unwrap().len(), 1);
    let fetched = api
        .get("/v1/apps/shop/segments/german-pro")
        .await
        .expect(200);
    assert_eq!(fetched["name"], "german-pro");

    // Preview everyone.
    let everyone = api
        .post("/v1/apps/shop/audiences/preview", &json!("everyone"))
        .await
        .expect(200);
    assert_eq!(
        everyone,
        json!({
            "devices": 3,
            "users": 2,
            "by_provider": { "apns": 2, "fcm": 1 },
            "is_complete": true,
        })
    );

    // Preview named segment matches only Ann's modern iPad (non-numeric "dev-build" excluded).
    let seg_preview = api
        .post(
            "/v1/apps/shop/audiences/preview",
            &json!({ "segment": "german-pro" }),
        )
        .await
        .expect(200);
    assert_eq!(
        seg_preview,
        json!({
            "devices": 1,
            "users": 1,
            "by_provider": { "apns": 1 },
            "is_complete": true,
        })
    );

    // Preview inline filter with negation and missing attributes.
    let missing_beta = api
        .post(
            "/v1/apps/shop/audiences/preview",
            &json!({
                "filter": {
                    "not": { "attribute": "beta", "is": true }
                }
            }),
        )
        .await
        .expect(200);
    assert_eq!(missing_beta["devices"], 2);
    assert_eq!(missing_beta["users"], 2);

    // Invalid filter (non-numeric version bound) is rejected with 422.
    api.put(
        "/v1/apps/shop/segments/bad",
        &json!({ "filter": { "app_version": { "at_least": "beta" } } }),
    )
    .await
    .refused(422, "invalid_request");

    // Erasing a user immediately removes their devices and subscriptions from previews.
    api.call(
        Method::PUT,
        &format!("{}/topics/vip", user_path(BOB)),
        &[],
        None,
    )
    .await
    .expect(204);
    api.delete(&user_path(BOB)).await.expect(202);
    eventually("erased user removed from topic preview", async || {
        let preview = api
            .post(
                "/v1/apps/shop/audiences/preview",
                &json!({ "topic": "vip" }),
            )
            .await
            .expect(200);
        (preview["devices"] == 0).then_some(())
    })
    .await;

    // Delete segment and confirm 404 afterwards.
    api.delete("/v1/apps/shop/segments/german-pro")
        .await
        .expect(204);
    api.get("/v1/apps/shop/segments/german-pro")
        .await
        .refused(404, "not_found");
}
