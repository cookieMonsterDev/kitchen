//! End-to-end tests for iOS Live Activities and broadcast channels (Phase 3C).

use serde_json::json;

use crate::{
    sim::behaviour::{Answer, Rule, Service},
    support::{
        ANN, BOB, CONTENT_MARKER, Database, Feature, Providers, ServerConfig, WebhookReceiver,
        android, client_token, ipad, list, on_apple_through_fcm, text,
    },
};

const START_TOKEN: &str = "11223344556677889900aabbccddeeff";
const UPDATE_TOKEN: &str = "aabbccddeeff00112233445566778899";
const FCM_UPDATE_TOKEN: &str = "ffeeddccbbaa99887766554433221100";

async fn start_live_activities_server()
-> (Database, Providers, WebhookReceiver, crate::support::Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::LiveActivities)
        .start()
        .await;
    (database, providers, receiver, server)
}

#[tokio::test]
async fn starts_updates_and_ends_live_activity_with_preview_and_fcm() {
    let (_database, providers, _receiver, server) = start_live_activities_server().await;
    let api = server.api();

    // Register devices: iOS (APNs), iOS without start token (APNs), iOS via FCM, and Android.
    api.register(ANN, "ios-ready", &ipad(1)).await;
    api.register(ANN, "ios-no-token", &ipad(2)).await;
    api.register(ANN, "ios-fcm", &on_apple_through_fcm(3)).await;
    api.register(ANN, "android", &android(4)).await;

    let ann_client = server.api_with(&client_token(ANN, json!({})));
    ann_client
        .put(
            "/v1/client/devices/ios-ready/activity-start-tokens/DeliveryAttributes",
            &json!({ "token": START_TOKEN }),
        )
        .await
        .expect(204);

    // 1. Preview and send Start.
    let start_req = json!({
        "to": { "user": ANN },
        "kind": "DeliveryAttributes",
        "name": "order-42",
        "attributes": { "orderId": "42" },
        "state": { "status": "preparing", "eta": 15 },
        "alert": { "title": format!("Order 42 {CONTENT_MARKER}"), "body": "Kitchen started", "sound": "default" },
        "stale_at": "2027-01-01T12:00:00Z"
    });
    let preview = api
        .post("/v1/apps/shop/activities/preview", &start_req)
        .await
        .expect(200);
    assert_eq!(preview["counts"]["send"], 1);
    assert_eq!(preview["counts"]["skip"], 3);
    assert_eq!(preview["counts"]["reasons"]["activity_unknown"], 2);
    assert_eq!(preview["counts"]["reasons"]["not_supported"], 1);

    let start_id = text(
        &api.post("/v1/apps/shop/activities", &start_req)
            .await
            .expect(202)["id"],
    )
    .to_owned();
    let start_done = api.finished(&start_id).await;
    assert_eq!(start_done["status"], "accepted");
    assert_eq!(start_done["accepted"], 1);
    assert_eq!(start_done["stopped"], 3);

    let deliveries = list(&start_done["deliveries"]);
    let by_device = |name: &str| {
        deliveries
            .iter()
            .find(|d| d["device"] == name)
            .unwrap_or_else(|| panic!("missing delivery for {name}"))
    };
    assert_eq!(by_device("ios-ready")["status"], "accepted");
    assert_eq!(
        by_device("ios-no-token")["reason"]["code"],
        "activity_unknown"
    );
    assert_eq!(by_device("ios-fcm")["reason"]["code"], "activity_unknown");
    assert_eq!(by_device("android")["reason"]["code"], "not_supported");

    // Verify APNs start request.
    let apns_start = providers.accepted_of(&start_id);
    assert_eq!(apns_start.len(), 1);
    assert_eq!(apns_start[0].path, format!("/3/device/{START_TOKEN}"));
    assert_eq!(apns_start[0].header("apns-push-type"), Some("liveactivity"));
    assert_eq!(
        apns_start[0].header("apns-topic"),
        Some("com.example.shop.push-type.liveactivity")
    );
    assert_eq!(apns_start[0].content["aps"]["event"], "start");
    assert_eq!(
        apns_start[0].content["aps"]["attributes-type"],
        "DeliveryAttributes"
    );
    assert_eq!(
        apns_start[0].content["aps"]["attributes"],
        json!({ "orderId": "42" })
    );
    assert_eq!(apns_start[0].content["aps"]["alert"]["sound"], "default");

    // 2. Register per-activity update tokens on both APNs iOS and FCM iOS devices.
    ann_client
        .put(
            "/v1/client/devices/ios-ready/activities/order-42",
            &json!({ "kind": "DeliveryAttributes", "token": UPDATE_TOKEN }),
        )
        .await
        .expect(204);
    ann_client
        .put(
            "/v1/client/devices/ios-fcm/activities/order-42",
            &json!({ "kind": "DeliveryAttributes", "token": FCM_UPDATE_TOKEN }),
        )
        .await
        .expect(204);

    // Update by activity name reaches both devices (APNs + FCM live_activity_token).
    let update_id = text(
        &api.post(
            "/v1/apps/shop/activities/order-42/updates",
            &json!({ "state": { "status": "on_the_way", "eta": 5 } }),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    let update_done = api.finished(&update_id).await;
    assert_eq!(update_done["status"], "accepted");
    assert_eq!(update_done["accepted"], 2);

    let update_reqs = providers.accepted_of(&update_id);
    assert_eq!(update_reqs.len(), 2);
    let apns_upd = update_reqs
        .iter()
        .find(|r| r.service == Service::Apns)
        .expect("APNs update");
    assert_eq!(apns_upd.path, format!("/3/device/{UPDATE_TOKEN}"));
    assert_eq!(apns_upd.content["aps"]["event"], "update");
    assert_eq!(
        apns_upd.content["aps"]["content-state"],
        json!({ "status": "on_the_way", "eta": 5 })
    );
    let fcm_upd = update_reqs
        .iter()
        .find(|r| r.service == Service::Fcm)
        .expect("FCM update");
    assert_eq!(
        fcm_upd.content["message"]["apns"]["live_activity_token"],
        FCM_UPDATE_TOKEN
    );
    assert_eq!(
        fcm_upd.content["message"]["apns"]["headers"]["apns-push-type"],
        "liveactivity"
    );

    // 3. End with dismissal-date.
    let end_id = text(
        &api.post(
            "/v1/apps/shop/activities/order-42/end",
            &json!({
                "state": { "status": "delivered" },
                "dismiss_at": "2027-01-01T13:00:00Z"
            }),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    let end_done = api.finished(&end_id).await;
    assert_eq!(end_done["status"], "accepted");
    let end_apns = providers
        .accepted_of(&end_id)
        .into_iter()
        .find(|r| r.service == Service::Apns)
        .expect("APNs end");
    assert_eq!(end_apns.content["aps"]["event"], "end");
    assert!(end_apns.content["aps"]["dismissal-date"].is_i64());

    // Client deletes update token -> 204.
    ann_client
        .delete("/v1/client/devices/ios-ready/activities/order-42")
        .await
        .expect(204);
}

#[tokio::test]
async fn dead_activity_token_deletes_only_activity_row_and_never_the_device() {
    let (_database, providers, receiver, server) = start_live_activities_server().await;
    let api = server.api();

    api.register(ANN, "ios", &ipad(10)).await;
    let ann_client = server.api_with(&client_token(ANN, json!({})));
    ann_client
        .put(
            "/v1/client/devices/ios/activities/ride-9",
            &json!({ "kind": "RideAttributes", "token": UPDATE_TOKEN }),
        )
        .await
        .expect(204);

    // APNs returns 410 Unregistered for the activity update token.
    providers.follow([Rule::answer(
        Service::Apns,
        Answer::new(410)
            .json(&json!({ "reason": "Unregistered", "timestamp": 1_798_700_000_000_i64 })),
    )
    .device(UPDATE_TOKEN)]);

    let id = text(
        &api.post(
            "/v1/apps/shop/activities/ride-9/updates",
            &json!({ "state": { "eta": 2 } }),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    let done = api.finished(&id).await;
    assert_eq!(done["status"], "failed");
    assert_eq!(done["deliveries"][0]["reason"]["code"], "activity_unknown");

    // CRITICAL: Device MUST STILL BE REGISTERED (not removed) and NO `device.removed` event!
    let device = api.device(ANN, "ios").await.expect(200);
    assert!(
        device["removed"].is_null(),
        "device must not be removed: {device}"
    );
    assert!(
        receiver.events("device.removed").is_empty(),
        "dead Live Activity token must never emit device.removed"
    );

    // Subsequent update for the same activity name finds no active token (404), proving the
    // activity row WAS deleted.
    api.post(
        "/v1/apps/shop/activities/ride-9/updates",
        &json!({ "state": { "eta": 1 } }),
    )
    .await
    .refused(404, "not_found");

    // Regular push to the device still succeeds!
    providers.follow([]);
    let regular = api
        .deliver(&json!({ "to": { "user": ANN }, "title": "Still alive" }))
        .await;
    assert_eq!(regular["status"], "accepted");
}

#[tokio::test]
async fn broadcast_channels_create_start_with_channel_update_5120b_stores_0_and_delete() {
    let (_database, providers, _receiver, server) = start_live_activities_server().await;
    let api = server.api();

    // 1. Create broadcast channel with stores = 0.
    let created = api
        .post(
            "/v1/apps/shop/activity-channels",
            &json!({ "name": "finals-2027", "stores": 0 }),
        )
        .await
        .expect(201);
    let channel_id = text(&created["channel_id"]).to_owned();
    assert_eq!(created["name"], "finals-2027");
    assert_eq!(created["stores"], 0);
    assert_eq!(created["environment"], "production");

    let listed = api.get("/v1/apps/shop/activity-channels").await.expect(200);
    assert_eq!(listed["channels"].as_array().unwrap().len(), 1);

    // 2. Start a Live Activity subscribing to the channel (`input-push-channel`, iOS 18+).
    api.register(BOB, "iphone", &ipad(20)).await;
    let bob_client = server.api_with(&client_token(BOB, json!({})));
    bob_client
        .put(
            "/v1/client/devices/iphone/activity-start-tokens/ScoreAttributes",
            &json!({ "token": START_TOKEN }),
        )
        .await
        .expect(204);

    let start_id = text(
        &api.post(
            "/v1/apps/shop/activities",
            &json!({
                "to": { "user": BOB },
                "kind": "ScoreAttributes",
                "name": "finals-2027",
                "channel": "finals-2027",
                "attributes": { "match": "Finals" },
                "state": { "score": "0-0" },
                "alert": { "title": "Kickoff", "body": "The match has started" }
            }),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    assert_eq!(api.finished(&start_id).await["status"], "accepted");
    let start_push = providers.accepted_of(&start_id);
    assert_eq!(
        start_push[0].content["aps"]["input-push-channel"],
        channel_id
    );

    // 3. Broadcast update with > 4096 bytes (up to 5,120 bytes) and expires_in > 0 still sends
    // `apns-expiration: 0` because `stores == 0`, and matches preview!
    let large_update = json!({
        "state": { "score": "2-1", "commentary": "x".repeat(4500) },
        "expires_in": 3600
    });
    let preview = api
        .post(
            "/v1/apps/shop/activities/finals-2027/updates/preview",
            &large_update,
        )
        .await
        .expect(200);
    assert_eq!(preview["counts"]["send"], 1);
    assert_eq!(preview["payloads"][0]["limit"], 5120);
    assert!(preview["payloads"][0]["size"].as_u64().unwrap() > 4096);
    assert_eq!(preview["payloads"][0]["headers"]["apns-expiration"], "0");

    let update_id = text(
        &api.post(
            "/v1/apps/shop/activities/finals-2027/updates",
            &large_update,
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    assert_eq!(api.finished(&update_id).await["status"], "accepted");
    let broadcast_reqs = providers.accepted_of(&update_id);
    assert_eq!(broadcast_reqs.len(), 1);
    assert_eq!(
        broadcast_reqs[0].path,
        "/4/broadcasts/apps/com.example.shop"
    );
    assert_eq!(
        broadcast_reqs[0].header("apns-channel-id"),
        Some(channel_id.as_str())
    );
    assert_eq!(
        broadcast_reqs[0].header("apns-push-type"),
        Some("liveactivity")
    );
    assert_eq!(broadcast_reqs[0].header("apns-expiration"), Some("0"));
    assert!(broadcast_reqs[0].header("apns-topic").is_none());

    // 4. Broadcast end.
    let end_id = text(
        &api.post(
            "/v1/apps/shop/activities/finals-2027/end",
            &json!({ "state": { "score": "2-1", "final": true } }),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    assert_eq!(api.finished(&end_id).await["status"], "accepted");

    // 5. Delete broadcast channel -> 204.
    api.delete("/v1/apps/shop/activity-channels/finals-2027")
        .await
        .expect(204);
    let listed = api.get("/v1/apps/shop/activity-channels").await.expect(200);
    assert!(listed["channels"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn skips_live_activities_when_encryption_is_required() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .turn_on(Feature::LiveActivities)
        .turn_on(Feature::Encryption)
        .shop(|app| app.set("encryption", "required", true))
        .start()
        .await;
    let api = server.api();

    api.register(ANN, "ios", &ipad(30)).await;
    let ann_client = server.api_with(&client_token(ANN, json!({})));
    ann_client
        .put(
            "/v1/client/devices/ios/activity-start-tokens/DeliveryAttributes",
            &json!({ "token": START_TOKEN }),
        )
        .await
        .expect(204);

    let req = json!({
        "to": { "user": ANN },
        "kind": "DeliveryAttributes",
        "name": "order-enc",
        "attributes": {},
        "state": { "step": 1 },
        "alert": { "title": "Order", "body": "Started" }
    });
    let preview = api
        .post("/v1/apps/shop/activities/preview", &req)
        .await
        .expect(200);
    assert_eq!(preview["counts"]["skip"], 1);
    assert_eq!(preview["counts"]["reasons"]["not_supported"], 1);

    let id = text(&api.post("/v1/apps/shop/activities", &req).await.expect(202)["id"]).to_owned();
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "skipped");
    assert_eq!(finished["deliveries"][0]["reason"]["code"], "not_supported");
    assert!(providers.accepted_of(&id).is_empty());
}
