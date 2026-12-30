//! Feature tour across all 19 server configurations (all off, each of the 17 features alone, and
//! all on). Each package fills in its `tour/<feature>.rs` hooks.

use serde_json::json;

use crate::{
    sim::behaviour::Service,
    support::{
        ANN, CONTENT_MARKER, Database, Feature, Providers, ServerConfig, WebhookReceiver,
        eventually, ipad, message_path, message_to, story, text,
    },
    tour::{self, TourContext},
};

const TOUR_EVENTS: &[&str] = &[
    "message.*",
    "device.*",
    "provider.*",
    "user.*",
    "campaign.*",
];

/// Returns all 19 configurations: all off, each of the 17 features alone, and all on.
fn configurations() -> Vec<(&'static str, Vec<Feature>)> {
    let mut configs = Vec::with_capacity(Feature::ALL.len() + 2);
    configs.push(("all_off", Vec::new()));
    for &feature in Feature::ALL {
        configs.push((feature.setting(), vec![feature]));
    }
    configs.push(("all_on", Feature::ALL.to_vec()));
    configs
}

async fn run_tour(name: &str, enabled: &[Feature], providers: &Providers) {
    let database = Database::new();
    let receiver = WebhookReceiver::start().await;
    let mut config =
        ServerConfig::new(&database, providers, &receiver).webhook("main", &receiver, TOUR_EVENTS);
    for &feature in enabled {
        config = config.turn_on(feature);
    }
    let server = config.start().await;
    let api = server.api();

    // Core tour: register device, preview message, send message, read story, receive event.
    api.register(ANN, "tour-ipad", &ipad(1)).await;

    let preview = api
        .post("/v1/apps/shop/messages/preview", &message_to(ANN))
        .await
        .expect(200);
    assert_eq!(preview["counts"]["send"], json!(1), "{name}");

    let before_pushes = providers.accepted(Service::Apns).len();
    let id = api.send(&message_to(ANN)).await;

    providers.wait_for(Service::Apns, before_pushes + 1).await;
    let path = message_path(&id);
    let finished = eventually("tour message finished", async || {
        let body = api.get(&path).await.expect(200);
        (!body["finished_at"].is_null()).then_some(body)
    })
    .await;
    assert_eq!(finished["status"], "accepted", "{name}");
    assert!(!story(&finished).is_empty(), "{name}");

    eventually("tour webhook event", async || {
        receiver
            .events("message.accepted")
            .into_iter()
            .find(|event| event["data"]["id"] == id)
    })
    .await;

    // Campaign step: register 9 more devices (10 total), start a campaign, receive events.
    for index in 2..=10 {
        api.register(&format!("tour-u{index}"), "tour-ipad", &ipad(index))
            .await;
    }
    let before_campaign = providers.accepted(Service::Apns).len();
    let cmp_created = api
        .post(
            "/v1/apps/shop/campaigns",
            &json!({
                "name": "Tour campaign",
                "audience": "everyone",
                "title": format!("Campaign {CONTENT_MARKER}"),
                "text": format!("Body {CONTENT_MARKER}"),
            }),
        )
        .await
        .expect(202);
    let cmp_id = text(&cmp_created["id"]).to_owned();
    providers
        .wait_for(Service::Apns, before_campaign + 10)
        .await;
    let cmp_path = format!("/v1/apps/shop/campaigns/{cmp_id}");
    let cmp_finished = eventually("tour campaign finished", async || {
        let body = api.get(&cmp_path).await.expect(200);
        (body["status"] == "finished").then_some(body)
    })
    .await;
    assert_eq!(cmp_finished["counts"]["accepted"], json!(10), "{name}");
    eventually("tour campaign.finished webhook", async || {
        receiver
            .events("campaign.finished")
            .into_iter()
            .find(|event| event["data"]["id"] == cmp_id)
    })
    .await;

    let ctx = TourContext {
        api: &api,
        providers,
        receiver: &receiver,
    };
    for &feature in Feature::ALL {
        if enabled.contains(&feature) {
            tour::run_on(feature, &ctx).await;
        } else {
            tour::run_off(feature, &ctx).await;
        }
    }
}

#[tokio::test]
async fn feature_tour_across_all_19_configurations() {
    let providers = Providers::start().await;
    let configs = configurations();
    assert_eq!(configs.len(), 19);
    for (name, enabled) in configs {
        run_tour(name, &enabled, &providers).await;
    }
}
