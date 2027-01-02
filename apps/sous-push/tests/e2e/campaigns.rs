//! Campaigns: the API, the preview, "why not", events, local times and the loss of a node.

use std::{collections::HashMap, time::Duration};

use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use reqwest::Method;
use serde_json::{Value, json};

use crate::{
    sim::behaviour::{Answer, Behaviour, Rule, Service},
    support::{
        ANN, Api, BOB, CONTENT_MARKER, Database, Providers, ServerConfig, WebhookReceiver, android,
        apns_token, eventually, ipad, list, start_server, text, time, with,
    },
};

const CAMPAIGNS: &str = "/v1/apps/shop/campaigns";
const CAMPAIGN_EVENTS: &[&str] = &["campaign.*", "device.*"];

fn campaign_body(audience: Value) -> Value {
    json!({
        "name": "E2E campaign",
        "audience": audience,
        "title": format!("Campaign title {CONTENT_MARKER}"),
        "text": format!("Campaign body {CONTENT_MARKER}"),
    })
}

fn format_local(ts: Timestamp, zone: &str) -> String {
    TimeZone::get(zone)
        .unwrap()
        .to_datetime(ts)
        .strftime("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

async fn wait_campaign_finished(api: &Api, id: &str) -> Value {
    let path = format!("{CAMPAIGNS}/{id}");
    eventually(&format!("campaign {id} finished"), async || {
        let body = api.get(&path).await.expect(200);
        (body["status"] == "finished").then_some(body)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_idempotency_events_and_preview_match_real_campaign() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, CAMPAIGN_EVENTS)
        .start()
        .await;
    let api = server.api();

    // Register 4 APNs and 2 FCM devices across 6 users.
    for i in 1..=4 {
        api.register(&format!("cmp-ios-{i}"), "phone", &ipad(i))
            .await;
    }
    for i in 1..=2 {
        api.register(&format!("cmp-and-{i}"), "phone", &android(i))
            .await;
    }

    // Reject unsupported campaign fields (group, only_when_needed, fallback_after) with 422.
    for (field, value) in [
        ("group", json!("chat-1")),
        ("only_when_needed", json!(true)),
        ("fallback_after", json!(300)),
    ] {
        let body = with(campaign_body(json!("everyone")), json!({ field: value }));
        api.post(CAMPAIGNS, &body)
            .await
            .refused(422, "invalid_request");
    }

    // Missing segment returns 404.
    api.post(
        CAMPAIGNS,
        &campaign_body(json!({ "segment": "nonexistent" })),
    )
    .await
    .refused(404, "not_found");

    // Preview before sending: counts and payloads must match the real campaign that follows.
    let body = campaign_body(json!("everyone"));
    let preview = api
        .post(&format!("{CAMPAIGNS}/preview"), &body)
        .await
        .expect(200);
    assert_eq!(preview["is_complete"], true);
    assert_eq!(preview["counts"]["send"], 6);
    assert_eq!(preview["counts"]["wait"], 0);
    assert_eq!(preview["counts"]["fail"], 0);
    let preview_providers: Vec<_> = list(&preview["payloads"])
        .iter()
        .map(|p| text(&p["provider"]))
        .collect();
    assert!(preview_providers.contains(&"apns"));
    assert!(preview_providers.contains(&"fcm"));

    // Create with Idempotency-Key -> 202; repeat -> 200 same ID; conflict -> 409.
    let created = api
        .call(
            Method::POST,
            CAMPAIGNS,
            &[("idempotency-key", "spring-launch-1")],
            Some(body.to_string()),
        )
        .await
        .expect(202);
    let id = text(&created["id"]).to_owned();
    assert!(id.starts_with("cmp_"));

    let repeated = api
        .call(
            Method::POST,
            CAMPAIGNS,
            &[("idempotency-key", "spring-launch-1")],
            Some(body.to_string()),
        )
        .await
        .expect(200);
    assert_eq!(repeated["id"], id);

    let different = with(body.clone(), json!({ "name": "Other name" }));
    api.call(
        Method::POST,
        CAMPAIGNS,
        &[("idempotency-key", "spring-launch-1")],
        Some(different.to_string()),
    )
    .await
    .refused(409, "idempotency_conflict");

    // Wait for completion and compare with preview counts.
    providers.wait_for(Service::Apns, 4).await;
    providers.wait_for(Service::Fcm, 2).await;
    let finished = wait_campaign_finished(&api, &id).await;
    assert_eq!(finished["counts"]["devices"], preview["counts"]["send"]);
    assert_eq!(finished["counts"]["accepted"], preview["counts"]["send"]);
    assert_eq!(finished["counts"]["failed"], 0);
    assert_eq!(finished["counts"]["stopped"], 0);
    assert_eq!(finished["counts"]["delivered"], Value::Null);
    assert_eq!(finished["counts"]["opened"], Value::Null);
    assert!(finished["started_at"].is_string());
    assert!(finished["finished_at"].is_string());
    assert!(!list(&finished["story"]).is_empty());

    // Paginated GET /campaigns list returns our campaign.
    let listed = api.get(&format!("{CAMPAIGNS}?limit=10")).await.expect(200);
    assert_eq!(list(&listed["campaigns"]).len(), 1);
    assert_eq!(listed["campaigns"][0]["id"], id);
    assert_eq!(listed["next_cursor"], Value::Null);

    // Webhook events arrived in chronological order: campaign.started <= campaign.finished.
    let started_ev = eventually("campaign.started event", async || {
        receiver
            .events("campaign.started")
            .into_iter()
            .find(|ev| ev["data"]["id"] == id)
    })
    .await;
    let finished_ev = eventually("campaign.finished event", async || {
        receiver
            .events("campaign.finished")
            .into_iter()
            .find(|ev| ev["data"]["id"] == id)
    })
    .await;
    assert!(
        time(&started_ev["timestamp"]) <= time(&finished_ev["timestamp"]),
        "events out of order: started={started_ev} finished={finished_ev}"
    );
    assert_eq!(finished_ev["data"]["accepted"], 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_resume_cancel_and_already_finished_conflicts() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, CAMPAIGN_EVENTS)
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    // Schedule 1 hour ahead so status starts as `scheduled`.
    let future = (Timestamp::now() + SignedDuration::from_hours(1)).to_string();
    let created = api
        .post(
            CAMPAIGNS,
            &with(
                campaign_body(json!("everyone")),
                json!({ "send_at": future }),
            ),
        )
        .await
        .expect(202);
    let id = text(&created["id"]).to_owned();

    let scheduled = api.get(&format!("{CAMPAIGNS}/{id}")).await.expect(200);
    assert_eq!(scheduled["status"], "scheduled");

    // Pause -> paused.
    let paused = api
        .call(Method::POST, &format!("{CAMPAIGNS}/{id}/pause"), &[], None)
        .await
        .expect(200);
    assert_eq!(paused["status"], "paused");
    receiver.event_of(&id, "campaign.paused").await;

    // Resume -> scheduled, because it has not started yet.
    let resumed = api
        .call(Method::POST, &format!("{CAMPAIGNS}/{id}/resume"), &[], None)
        .await
        .expect(200);
    assert_eq!(resumed["status"], "scheduled");
    assert_eq!(resumed["started_at"], Value::Null);
    receiver.event_of(&id, "campaign.resumed").await;

    // Cancel -> cancelled.
    let cancelled = api
        .call(Method::POST, &format!("{CAMPAIGNS}/{id}/cancel"), &[], None)
        .await
        .expect(200);
    assert_eq!(cancelled["status"], "cancelled");
    receiver.event_of(&id, "campaign.cancelled").await;

    // Further transitions return 409 already_finished.
    for action in ["pause", "resume", "cancel"] {
        api.call(
            Method::POST,
            &format!("{CAMPAIGNS}/{id}/{action}"),
            &[],
            None,
        )
        .await
        .refused(409, "already_finished");
    }
    assert!(providers.accepted(Service::Apns).is_empty());
    assert!(receiver.events("campaign.started").is_empty());

    let kinds = ["campaign.paused", "campaign.resumed", "campaign.cancelled"];
    let events = kinds.map(|kind| time(&receiver.events(kind)[0]["timestamp"]));
    assert!(events.is_sorted(), "{events:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn why_not_covers_recorded_derived_and_unknown_certainties() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();

    api.register(ANN, "phone", &ipad(1)).await;
    api.register(BOB, "phone", &android(1)).await;

    // 1. Recorded: scheduled campaign -> not_reached_yet; after cancel -> campaign_cancelled.
    let future = (Timestamp::now() + SignedDuration::from_hours(1)).to_string();
    let sched_id = text(
        &api.post(
            CAMPAIGNS,
            &with(
                campaign_body(json!("everyone")),
                json!({ "send_at": future }),
            ),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    let why_sched = api
        .get(&format!("{CAMPAIGNS}/{sched_id}/users/{ANN}"))
        .await
        .expect(200);
    assert_eq!(why_sched["certainty"], "recorded");
    assert_eq!(why_sched["status"], Value::Null);
    assert_eq!(why_sched["reason"]["code"], "not_reached_yet");

    api.call(
        Method::POST,
        &format!("{CAMPAIGNS}/{sched_id}/cancel"),
        &[],
        None,
    )
    .await
    .expect(200);
    let why_cancelled = api
        .get(&format!("{CAMPAIGNS}/{sched_id}/users/{ANN}"))
        .await
        .expect(200);
    assert_eq!(why_cancelled["certainty"], "recorded");
    assert_eq!(why_cancelled["reason"]["code"], "campaign_cancelled");

    // A filter in the request, also in the previews.
    let only_ios = json!({ "filter": { "platform": ["ios"] } });
    let audience = api
        .post("/v1/apps/shop/audiences/preview", &only_ios)
        .await
        .expect(200);
    assert_eq!(audience["devices"], 1);
    let preview = api
        .post(&format!("{CAMPAIGNS}/preview"), &campaign_body(only_ios))
        .await
        .expect(200);
    assert_eq!(preview["counts"]["send"], 1);

    // 2. Derived: iOS-only filter campaign -> BOB is not_in_audience, ANN is accepted,
    //    and a later-registered user is registered_later.
    let filter_id = text(
        &api.post(
            CAMPAIGNS,
            &campaign_body(json!({ "filter": { "platform": ["ios"] } })),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    wait_campaign_finished(&api, &filter_id).await;

    let why_bob = api
        .get(&format!("{CAMPAIGNS}/{filter_id}/users/{BOB}"))
        .await
        .expect(200);
    assert_eq!(why_bob["certainty"], "derived");
    assert_eq!(why_bob["reason"]["code"], "not_in_audience");

    let why_ann = api
        .get(&format!("{CAMPAIGNS}/{filter_id}/users/{ANN}"))
        .await
        .expect(200);
    assert_eq!(why_ann["certainty"], "derived");
    assert_eq!(why_ann["status"], "accepted");

    // Register a brand-new user after the campaign finished -> registered_later.
    api.register("late-user", "phone", &ipad(9)).await;
    let why_late = api
        .get(&format!("{CAMPAIGNS}/{filter_id}/users/late-user"))
        .await
        .expect(200);
    assert_eq!(why_late["certainty"], "derived");
    assert_eq!(why_late["reason"]["code"], "registered_later");

    // 3. Unknown(changed_since): change ANN's language after campaign finished.
    api.put(
        &format!("/v1/apps/shop/users/{ANN}/devices/phone"),
        &with(ipad(1), json!({ "language": "fr-FR" })),
    )
    .await
    .expect(200);
    let why_changed = api
        .get(&format!("{CAMPAIGNS}/{filter_id}/users/{ANN}"))
        .await
        .expect(200);
    assert_eq!(why_changed["certainty"], "unknown");
    assert_eq!(why_changed["reason"]["code"], "changed_since");
    assert_eq!(why_changed["counts"]["accepted"], 1);

    // 4. Unknown(not_recorded): campaign with mixed accepted + failed counts.
    api.register("mixed-good", "phone", &ipad(20)).await;
    api.register("mixed-bad", "phone", &ipad(21)).await;
    providers.follow([Rule::answer(
        Service::Apns,
        Answer::new(400).json(&json!({ "reason": "BadDeviceToken" })),
    )
    .device(apns_token(21))]);
    let mixed_id = text(
        &api.post(
            CAMPAIGNS,
            &campaign_body(json!({ "filter": { "platform": ["ios"] } })),
        )
        .await
        .expect(202)["id"],
    )
    .to_owned();
    let mixed = wait_campaign_finished(&api, &mixed_id).await;
    assert_eq!(mixed["counts"]["failed"], 1);
    assert!(mixed["counts"]["accepted"].as_u64().unwrap() >= 1);

    let why_mixed = api
        .get(&format!("{CAMPAIGNS}/{mixed_id}/users/mixed-good"))
        .await
        .expect(200);
    assert_eq!(why_mixed["certainty"], "unknown");
    assert_eq!(why_mixed["reason"]["code"], "not_recorded");
    assert_eq!(why_mixed["counts"]["failed"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_time_campaign_separates_three_time_zones() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, CAMPAIGN_EVENTS)
        .start()
        .await;
    let api = server.api();

    // Register 3 devices in 3 distinct time zones.
    api.register(
        "tz-berlin",
        "phone",
        &with(ipad(31), json!({ "time_zone": "Europe/Berlin" })),
    )
    .await;
    api.register(
        "tz-ny",
        "phone",
        &with(ipad(32), json!({ "time_zone": "America/New_York" })),
    )
    .await;
    api.register(
        "tz-tokyo",
        "phone",
        &with(ipad(33), json!({ "time_zone": "Asia/Tokyo" })),
    )
    .await;

    // Pick a wall-clock time that is 2 seconds in the future in Europe/Berlin.
    // In America/New_York (~6h behind) it is hours in the future; in Asia/Tokyo (~7-8h ahead) it
    // passed >1h ago and rolls to tomorrow.
    let target_berlin = Timestamp::now() + SignedDuration::from_secs(2);
    let local_str = format_local(target_berlin, "Europe/Berlin");
    let body = with(
        campaign_body(json!("everyone")),
        json!({ "send_at_local": local_str, "expires_in": 60 }),
    );

    // Preview reports 3 distinct parts (one per time zone) with different start times.
    let preview = api
        .post(&format!("{CAMPAIGNS}/preview"), &body)
        .await
        .expect(200);
    assert_eq!(preview["is_complete"], true);
    assert_eq!(list(&preview["parts"]).len(), 3);
    // Each counts at the start of its part.
    assert_eq!(preview["counts"]["send"], 3);
    let assumptions = list(&preview["assumptions"]).iter();
    let mut codes = assumptions.map(|assumption| text(&assumption["code"]));
    assert!(codes.any(|code| code == "later_facts"), "{preview}");

    // Start the campaign: only Berlin's device should be delivered now.
    let id = text(&api.post(CAMPAIGNS, &body).await.expect(202)["id"]).to_owned();
    providers.wait_for(Service::Apns, 1).await;
    let accepted = providers.accepted(Service::Apns);
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].device, apns_token(31));

    // New York and Tokyo have not been reached yet.
    for user in ["tz-ny", "tz-tokyo"] {
        let why = api
            .get(&format!("{CAMPAIGNS}/{id}/users/{user}"))
            .await
            .expect(200);
        assert_eq!(why["certainty"], "recorded", "{user}: {why}");
        assert_eq!(why["reason"]["code"], "not_reached_yet", "{user}: {why}");
    }

    // It runs until its last part has ended, so there is a progress after 10 seconds.
    let progress = receiver.event_of(&id, "campaign.progress").await;
    assert_eq!(progress["accepted"], 1);

    // Cancel remaining future parts cleanly.
    let cancelled = api
        .call(Method::POST, &format!("{CAMPAIGNS}/{id}/cancel"), &[], None)
        .await
        .expect(200);
    assert_eq!(cancelled["status"], "cancelled");
}

async fn verify_campaign_after_failover(
    api: &Api,
    providers: &Providers,
    receiver: &WebhookReceiver,
    id: &str,
    expected_devices: u32,
) {
    let finished = crate::support::within(
        Duration::from_secs(45),
        "campaign finished after failover",
        async || {
            let view = api.get(&format!("{CAMPAIGNS}/{id}")).await.expect(200);
            (view["status"] == "finished").then_some(view)
        },
    )
    .await;
    assert_eq!(finished["counts"]["devices"], expected_devices);
    assert_eq!(finished["counts"]["failed"], 0);
    assert_eq!(finished["counts"]["stopped"], 0);
    assert!(finished["counts"]["accepted"].as_u64().unwrap() >= u64::from(expected_devices));

    let accepted = providers.accepted(Service::Apns);
    let repeats = providers.repeats();
    assert!(
        repeats <= u64::from(expected_devices),
        "repeats exceeded audience size: {repeats}"
    );
    assert_eq!(
        accepted.len() as u64 - repeats,
        u64::from(expected_devices),
        "every recipient must be delivered at least once"
    );
    let mut collapse_ids: HashMap<&str, Option<&str>> = HashMap::new();
    for push in &accepted {
        let cid = push.header("apns-collapse-id");
        assert!(cid.is_some_and(|v| !v.is_empty()), "missing collapse id");
        if let Some(prev) = collapse_ids.insert(push.device.as_str(), cid) {
            assert_eq!(prev, cid, "repeat must keep the same apns-collapse-id");
        }
    }
    for i in 1..=expected_devices {
        let token = apns_token(i);
        assert!(
            collapse_ids.contains_key(token.as_str()),
            "missing delivery for device {i}"
        );
    }

    let event = receiver.event_of(id, "campaign.finished").await;
    assert_eq!(event["failed"], 0);
    assert_eq!(event["stopped"], 0);
    assert!(event["accepted"].as_u64().unwrap() >= u64::from(expected_devices));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_node_finishes_campaign_after_first_node_stops() {
    let database = Database::new();
    let providers = Providers::start().await;
    providers.behave(Behaviour {
        delay_ms: 20..=60,
        ..Behaviour::default()
    });
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver)
        .set("LEASE_SECONDS", 5)
        .webhook("main", &receiver, CAMPAIGN_EVENTS);

    let first = config.clone().start().await;
    let api1 = first.api();
    for i in 1..=30 {
        api1.register(&format!("failover-u{i:02}"), "phone", &ipad(i))
            .await;
    }

    // Slow speed so the campaign is still in progress when the first node stops.
    let body = with(campaign_body(json!("everyone")), json!({ "speed": 600 }));
    let id = text(&api1.post(CAMPAIGNS, &body).await.expect(202)["id"]).to_owned();
    providers.wait_for(Service::Apns, 1).await;

    // Stop the first node mid-campaign and start a second node on the same database.
    first.kill();
    let second = config.start().await;
    let api2 = second.api();

    verify_campaign_after_failover(&api2, &providers, &receiver, &id, 30).await;
}

/// Multi-node live failover on PostgreSQL: node 1 is killed while node 2 is already running and
/// finishes the campaign.
mod with_postgres {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs compose.test.yaml"]
    async fn live_second_node_finishes_campaign_when_first_node_is_killed() {
        let database = Database::new();
        assert!(database.is_postgres(), "two nodes need PostgreSQL");
        let providers = Providers::start().await;
        providers.behave(Behaviour {
            delay_ms: 20..=60,
            ..Behaviour::default()
        });
        let receiver = WebhookReceiver::start().await;
        let config = ServerConfig::new(&database, &providers, &receiver)
            .set("LEASE_SECONDS", 5)
            .webhook("main", &receiver, CAMPAIGN_EVENTS);

        let (first, second) = tokio::join!(config.clone().start(), config.start());
        let api1 = first.api();
        let api2 = second.api();
        for i in 1..=30 {
            api1.register(&format!("pg-failover-{i:02}"), "phone", &ipad(i))
                .await;
        }

        let body = with(campaign_body(json!("everyone")), json!({ "speed": 600 }));
        let id = text(&api1.post(CAMPAIGNS, &body).await.expect(202)["id"]).to_owned();
        providers.wait_for(Service::Apns, 1).await;

        first.kill();

        verify_campaign_after_failover(&api2, &providers, &receiver, &id, 30).await;
    }
}
