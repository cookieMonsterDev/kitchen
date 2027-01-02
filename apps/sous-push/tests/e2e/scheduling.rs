//! End-to-end tests for fixed-time (`send_at`) and local-time (`send_at_local`) scheduling (Phase 2C).

use std::time::Duration;

use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde_json::json;

use crate::support::{
    ANN, BOB, Database, Providers, ServerConfig, WebhookReceiver, ipad, message_to, only_delivery,
    start_server, steps, text, time, with,
};

fn format_local(ts: Timestamp, zone: &str) -> String {
    TimeZone::get(zone)
        .unwrap()
        .to_datetime(ts)
        .strftime("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixed_send_at_waits_previews_and_delivers_on_time() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let send_at = Timestamp::now() + SignedDuration::from_secs(3);
    let send_at_str = send_at.to_string();
    let request = with(
        message_to(ANN),
        json!({ "send_at": send_at_str, "expires_in": 60 }),
    );

    // Preview before send_at reports `wait` with reason `scheduled` and exact timestamp.
    let preview = api.preview(&request).await;
    assert_eq!(preview["counts"]["wait"], 1);
    assert_eq!(preview["counts"]["reasons"]["scheduled"], 1);
    assert_eq!(preview["devices"][0]["verdict"], "wait");
    assert_eq!(preview["devices"][0]["reason"]["code"], "scheduled");
    assert_eq!(
        time(&preview["devices"][0]["at"]).as_millisecond(),
        send_at.as_millisecond()
    );

    // Send and confirm it stays queued before `send_at`, then delivers after `send_at`.
    let id = api.send(&request).await;
    let queued = api.message(&id).await;
    assert_eq!(queued["status"], "queued");
    assert!(providers.accepted_of(&id).is_empty());

    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert!(time(&finished["finished_at"]).as_millisecond() + 50 >= send_at.as_millisecond());
    assert_eq!(providers.accepted_of(&id).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_counts_from_send_at_not_acceptance() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    // Scheduled 2 seconds ahead with only a 1-second lifetime: if expiry counted from acceptance,
    // it would expire before `send_at`.
    let send_at = Timestamp::now() + SignedDuration::from_secs(2);
    let request = with(
        message_to(ANN),
        json!({ "send_at": send_at.to_string(), "expires_in": 1 }),
    );

    let id = api.send(&request).await;
    let finished = api.finished(&id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(providers.accepted_of(&id).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_at_local_uses_user_timezone_and_matches_preview() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();

    // Ann is in America/New_York; Bob is in Europe/Berlin.
    api.register(
        ANN,
        "phone",
        &with(ipad(1), json!({ "time_zone": "America/New_York" })),
    )
    .await;
    api.register(
        BOB,
        "phone",
        &with(ipad(2), json!({ "time_zone": "Europe/Berlin" })),
    )
    .await;

    // Pick a wall-clock time that is 2 seconds in the future in New York.
    let target_ny = Timestamp::now() + SignedDuration::from_secs(2);
    let local_ny = format_local(target_ny, "America/New_York");
    let request_ann = with(
        message_to(ANN),
        json!({ "send_at_local": local_ny, "expires_in": 60 }),
    );

    let preview_ann = api.preview(&request_ann).await;
    assert_eq!(preview_ann["counts"]["wait"], 1);
    assert_eq!(preview_ann["devices"][0]["verdict"], "wait");
    assert_eq!(preview_ann["devices"][0]["reason"]["code"], "scheduled");

    let id_ann = api.send(&request_ann).await;
    let finished_ann = api.finished(&id_ann).await;
    assert_eq!(finished_ann["status"], "accepted");
    let delivery_ann = only_delivery(&finished_ann);
    assert!(
        steps(&delivery_ann)
            .iter()
            .any(|step| step == "waiting scheduled"),
        "{delivery_ann}"
    );
    assert_eq!(providers.accepted_of(&id_ann).len(), 1);

    // Pick a wall-clock time that passed 10 minutes ago in Berlin (< 1 hour grace -> send now).
    let recent_berlin = Timestamp::now() - SignedDuration::from_mins(10);
    let local_berlin = format_local(recent_berlin, "Europe/Berlin");
    let request_bob = with(
        message_to(BOB),
        json!({ "send_at_local": local_berlin, "expires_in": 60 }),
    );

    let preview_bob = api.preview(&request_bob).await;
    assert_eq!(preview_bob["counts"]["send"], 1);
    assert_eq!(preview_bob["devices"][0]["verdict"], "send");
    assert_eq!(preview_bob["devices"][0]["at"], "now");

    let id_bob = api.send(&request_bob).await;
    let finished_bob = api.finished(&id_bob).await;
    assert_eq!(finished_bob["status"], "accepted");
    assert_eq!(providers.accepted_of(&id_bob).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_message_can_be_cancelled_and_replaced_before_due_time() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    // Cancel a fixed-time scheduled message before it sends.
    let later = (Timestamp::now() + SignedDuration::from_mins(30)).to_string();
    let id = api
        .send(&with(message_to(ANN), json!({ "send_at": later })))
        .await;
    let cancelled = api.cancel(&id).await.expect(200);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["cancelled"], 1);
    assert!(providers.accepted_of(&id).is_empty());

    // A newer message with the same `replace_key` replaces an older scheduled message.
    let soon = (Timestamp::now() + SignedDuration::from_secs(2)).to_string();
    let old_id = api
        .send(&with(
            message_to(ANN),
            json!({ "send_at": soon, "replace_key": "order-99" }),
        ))
        .await;
    let new_id = api
        .send(&with(message_to(ANN), json!({ "replace_key": "order-99" })))
        .await;
    assert_eq!(api.finished(&new_id).await["status"], "accepted");

    let old_finished = api.finished(&old_id).await;
    assert_eq!(old_finished["status"], "replaced");
    assert_eq!(text(&old_finished["reason"]["code"]), "replaced_by_newer");
    assert!(providers.accepted_of(&old_id).is_empty());
    assert_eq!(providers.accepted_of(&new_id).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_message_survives_server_restart() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);

    let server = config.clone().start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let send_at = Timestamp::now() + SignedDuration::from_secs(3);
    let id = api
        .send(&with(
            message_to(ANN),
            json!({ "send_at": send_at.to_string(), "expires_in": 60 }),
        ))
        .await;
    assert_eq!(api.message(&id).await["status"], "queued");

    // Stop cleanly and start a fresh node on the same database before `send_at`.
    server.stop();
    let restarted = config.start().await;
    let api2 = restarted.api();

    let finished = api2.finished_within(Duration::from_secs(15), &id).await;
    assert_eq!(finished["status"], "accepted");
    assert_eq!(providers.accepted_of(&id).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_invalid_scheduling_inputs() {
    let (_database, _providers, _receiver, server) = start_server().await;
    let api = server.api();

    let ok_utc = (Timestamp::now() + SignedDuration::from_hours(1)).to_string();
    let too_far = (Timestamp::now() + SignedDuration::from_hours(366 * 24)).to_string();

    for body in [
        with(
            message_to(ANN),
            json!({ "send_at": ok_utc, "send_at_local": "2027-01-05T09:00" }),
        ),
        with(message_to(ANN), json!({ "send_at": too_far })),
        with(message_to(ANN), json!({ "send_at": "not-a-time" })),
        with(
            message_to(ANN),
            json!({ "send_at_local": "2027-01-05T09:00:00Z" }),
        ),
    ] {
        api.post("/v1/apps/shop/messages", &body)
            .await
            .refused(422, "invalid_request");
    }
}
