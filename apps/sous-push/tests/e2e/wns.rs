//! End-to-end tests for Windows Push Notification Services (WNS) (Phase 5C).

use serde_json::json;

use crate::{
    sim::behaviour::{Answer, Rule, Service},
    support::{
        ALL_EVENTS, ANN, BOB, CONTENT_MARKER, Database, Feature, Providers, Server, ServerConfig,
        WebhookReceiver, device_path, eventually, message_to, only_delivery, with,
        wns_channel_token, wns_device, wns_device_on,
    },
};

async fn start_wns() -> (Database, Providers, WebhookReceiver, Server) {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(Feature::Wns)
        .start()
        .await;
    (database, providers, receiver, server)
}

#[tokio::test]
async fn delivers_escaped_toast_xml_raw_and_shares_one_entra_token_across_hosts() {
    let (_database, providers, _receiver, server) = start_wns().await;
    let api = server.api();

    api.register(
        ANN,
        "win-1",
        &wns_device_on("wns2-db5p.notify.windows.com", 1),
    )
    .await;
    api.register(
        BOB,
        "win-2",
        &wns_device_on("wns2-par02p.notify.windows.com", 2),
    )
    .await;

    let rich = json!({
        "to": { "users": [ANN, BOB] },
        "title": format!("A < B & \"Order\" {CONTENT_MARKER}"),
        "subtitle": "Sub > line",
        "text": "Pickup 'today' & save",
        "category": "orders",
        "urgency": "urgent",
        "link": "https://shop.example/orders?id=42&src=wns",
        "image": "https://cdn.shop.example/orders/42.png?w=200&h=100",
        "sound": "ms-winsoundevent:Notification.Reminder",
        "actions": [
            { "id": "open", "title": "View & Open", "link": "https://shop.example/orders?id=42&a=1" },
            { "id": "ack", "title": "Ack 'now'" }
        ],
        "data": { "order": "42", "xml": "<tag>&\"quote\"" },
    });

    let preview = api.preview(&rich).await;
    assert_eq!(preview["counts"]["send"], 2);
    let wns_preview = preview["payloads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|payload| payload["provider"] == "wns")
        .expect("wns preview payload");
    let preview_xml = wns_preview["body"].as_str().unwrap();
    assert!(preview_xml.starts_with("<toast "));
    assert!(preview_xml.contains("A &lt; B &amp; &quot;Order&quot;"));

    let id = api.send(&rich).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");

    let accepted = providers.accepted(Service::Wns);
    assert_eq!(accepted.len(), 2);
    for push in &accepted {
        let xml = std::str::from_utf8(&push.body).unwrap();
        assert_eq!(xml, preview_xml);
        assert!(
            push.headers
                .iter()
                .any(|(k, v)| k == "x-wns-type" && v == "wns/toast")
        );
        assert!(
            push.headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "text/xml")
        );
        assert!(push.headers.iter().any(|(k, _)| k == "content-length"));
        assert!(
            push.headers
                .iter()
                .any(|(k, v)| k == "x-wns-priority" && v == "1")
        );
        assert_eq!(push.content["sous_push"]["id"], id);
        assert_eq!(push.content["order"], "42");
    }
    // One Entra ID login serves both WNS subdomains for the same app.
    assert_eq!(providers.requests(Service::WnsLogin).len(), 1);

    // Silent message goes out as wns/raw with application/octet-stream and X-WNS-Cache-Policy: cache.
    let silent = json!({
        "to": { "user": ANN },
        "silent": true,
        "data": { "sync": "inbox" }
    });
    let silent_id = api.send(&silent).await;
    let finished = api.finished(&silent_id).await;
    assert_eq!(finished["status"], "accepted");
    let accepted = providers.accepted(Service::Wns);
    assert_eq!(accepted.len(), 3);
    let raw = &accepted[2];
    assert!(
        raw.headers
            .iter()
            .any(|(k, v)| k == "x-wns-type" && v == "wns/raw")
    );
    assert!(
        raw.headers
            .iter()
            .any(|(k, v)| k == "content-type" && v == "application/octet-stream")
    );
    assert!(
        raw.headers
            .iter()
            .any(|(k, v)| k == "x-wns-cache-policy" && v == "cache")
    );
    assert_eq!(raw.content["sync"], "inbox");
    assert_eq!(raw.content["sous_push"]["silent"], true);

    // Payload exceeding 5,000 bytes is rejected before sending.
    let oversized = with(message_to(ANN), json!({ "text": "x".repeat(5000) }));
    api.post("/v1/apps/shop/messages", &oversized)
        .await
        .refused(422, "payload_too_large");
}

#[tokio::test]
async fn rejects_invalid_and_non_wns_channel_uris() {
    let (_database, _providers, _receiver, server) = start_wns().await;
    let api = server.api();

    for bad_channel in [
        "http://wns2-db5p.notify.windows.com/?token=1",
        "https://evil.example/?token=1",
        "https://127.0.0.1/?token=1",
        "https://10.0.0.1/?token=1",
        "https://wns2-db5p.notify.windows.com:8443/?token=1",
        "https://user:pass@wns2-db5p.notify.windows.com/?token=1",
        "https://wns2-db5p.notify.windows.com/?token=1#frag",
        "https://.notify.windows.com/?token=1",
        "https://notify.windows.com.evil.example/?token=1",
    ] {
        api.put(
            &device_path(ANN, "win-bad"),
            &json!({
                "platform": "windows",
                "address": { "wns": { "channel": bad_channel } },
            }),
        )
        .await
        .refused(422, "invalid_request");
    }
}

#[tokio::test]
async fn handles_410_young_channel_both_413_modes_404_406_and_401_renewal() {
    let (_database, providers, receiver, server) = start_wns().await;
    let api = server.api();

    api.register(ANN, "win-10", &wns_device(10)).await;
    api.register(BOB, "win-11", &wns_device(11)).await;

    // 410 on a freshly registered (young) channel MUST keep the device and fail with address_invalid.
    providers.follow([Rule::answer(
        Service::Wns,
        Answer::new(410).header(
            "x-wns-error-description",
            format!("Channel expired or blocked {CONTENT_MARKER}"),
        ),
    )
    .device(wns_channel_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "failed");
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "address_invalid"
    );
    let device = api.get(&device_path(ANN, "win-10")).await.expect(200);
    assert!(
        device["removed"].is_null(),
        "410 on a young WNS channel must keep the device"
    );

    // 200 with X-WNS-Status: dropped fails with dropped_by_provider.
    providers.follow([Rule::answer(
        Service::Wns,
        Answer::new(200).header("x-wns-status", "dropped"),
    )
    .device(wns_channel_token(10))
    .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "dropped_by_provider"
    );

    // Plain 413 fails permanently with payload_too_large.
    providers.follow([Rule::answer(Service::Wns, Answer::new(413))
        .device(wns_channel_token(10))
        .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(
        only_delivery(&finished)["reason"]["code"],
        "payload_too_large"
    );

    // 413 with X-WNS-Status: channelthrottled retries with Retry-After and succeeds.
    providers.follow([Rule::answer(
        Service::Wns,
        Answer::new(413)
            .header("x-wns-status", "channelthrottled")
            .retry_after(1),
    )
    .device(wns_channel_token(11))
    .times(1)]);
    let id = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(only_delivery(&finished)["tries"], 2);

    // 406 throttled retries with Retry-After and succeeds.
    providers.follow([Rule::answer(Service::Wns, Answer::new(406).retry_after(1))
        .device(wns_channel_token(11))
        .times(1)]);
    let id = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(only_delivery(&finished)["tries"], 2);

    // 404 removes the device and emits device.removed.
    providers.follow([Rule::answer(Service::Wns, Answer::new(404))
        .device(wns_channel_token(10))
        .times(1)]);
    let id = api.send(&message_to(ANN)).await;
    let finished = api.finished(&id).await;
    assert_eq!(only_delivery(&finished)["reason"]["code"], "device_gone");
    let device = api.get(&device_path(ANN, "win-10")).await.expect(200);
    assert_eq!(device["removed"]["reason"]["code"], "device_gone");
    eventually("device.removed webhook for WNS", async || {
        receiver
            .events("device.removed")
            .into_iter()
            .find(|event| event["data"]["device"] == "win-10")
    })
    .await;

    // 401 token expiry triggers a single Entra ID token renewal for concurrent sends.
    providers.follow([]);
    let logins_before = providers.requests(Service::WnsLogin).len();
    assert_eq!(logins_before, 1);

    providers.forget_access_tokens();
    let msg_a = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    let msg_b = api
        .send(&with(message_to(BOB), json!({ "expires_in": 120 })))
        .await;
    assert_eq!(api.finished(&msg_a).await["status"], "accepted");
    assert_eq!(api.finished(&msg_b).await["status"], "accepted");
    assert_eq!(
        providers.requests(Service::WnsLogin).len(),
        logins_before + 1,
        "Entra ID token should be renewed once for concurrent requests"
    );
    let _ = providers.take_notes();
}

#[tokio::test]
async fn refuses_wns_when_feature_is_off_and_runs_no_entra_login() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .start()
        .await;
    let api = server.api();

    let message = api
        .put(&device_path(ANN, "win-off"), &wns_device(20))
        .await
        .refused(409, "feature_off");
    assert!(message.contains("apps.shop.wns"), "{message}");
    assert!(
        providers.requests(Service::WnsLogin).is_empty(),
        "no Entra ID login when WNS is off"
    );
}
