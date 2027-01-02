//! Services that are away for a while, alone and together.

use std::{collections::HashSet, time::Duration};

use futures_util::future::join_all;
use serde_json::{Value, json};

use crate::{
    sim::behaviour::{Answer, Behaviour, Limits, Rule, Service},
    support::{
        ANN, Api, BOB, Database, Providers, Reply, Server, ServerConfig, WebhookReceiver,
        all_steps, android, apns_token, eventually, ipad, list, message_to, only_delivery,
        start_server, story, text, time, with, within,
    },
};

const MESSAGES: &str = "/v1/apps/shop/messages";
const CAMPAIGNS: &str = "/v1/apps/shop/campaigns";
const EVENT_BATCHES: &str = "/v1/event-batches";

/// A node on a database that a test can take away.
struct Node {
    server: Server,
    outage: Outage,
}

enum Outage {
    Gate(crate::support::Gate),
    Lock(Database),
}

/// Ends the outage when it is dropped.
struct Away<'a>(&'a Outage, Option<sqlx::AnyConnection>);

impl Outage {
    async fn begin(&self) -> Away<'_> {
        match self {
            Self::Gate(gate) => {
                gate.close();
                Away(self, None)
            }
            Self::Lock(database) => Away(self, database.lock().await),
        }
    }
}

impl Drop for Away<'_> {
    fn drop(&mut self) {
        if let Outage::Gate(gate) = self.0 {
            gate.open();
        }
        // Ends the transaction, and with it the lock.
        self.1.take();
    }
}

impl Node {
    async fn start(providers: &Providers, receiver: &WebhookReceiver) -> Option<Self> {
        Self::start_with(providers, receiver, |config| config).await
    }

    async fn start_with(
        providers: &Providers,
        receiver: &WebhookReceiver,
        tune: impl FnOnce(ServerConfig) -> ServerConfig,
    ) -> Option<Self> {
        let database = Database::new();
        let config =
            tune(ServerConfig::new(&database, providers, receiver).set("LEASE_SECONDS", 5));
        if database.volume().is_some() {
            eprintln!("skipped, because the file of a container is out of reach");
            return None;
        }
        let (config, outage) = if database.is_postgres() {
            let (gate, url) = database.gate().await;
            (config.set("DATABASE_URL", url), Outage::Gate(gate))
        } else {
            (config, Outage::Lock(database))
        };
        Some(Self {
            server: config.start().await,
            outage,
        })
    }
}

/// Sends until the server accepts the message, as the documentation asks backends to do.
async fn send_until_accepted(api: &Api, key: &str, message: &Value) -> String {
    eventually("an accepted message", async || {
        let answer = api.send_with_key(key, message).await;
        match answer.status {
            200 | 202 => Some(text(&answer.body["id"]).to_owned()),
            503 => None,
            _ => panic!("{answer:?}"),
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_that_is_away_stops_only_its_own_messages() {
    let (_database, providers, _receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(BOB, "phone", &android(1)).await;
    providers.apns.close();

    let waiting = api.send(&message_to(ANN)).await;
    api.has_status(&waiting, "waiting").await;
    assert_eq!(api.deliver(&message_to(BOB)).await["status"], "accepted");

    providers.apns.open();
    let message = api.finished_within(Duration::from_secs(60), &waiting).await;
    let delivery = only_delivery(&message);
    assert_eq!(delivery["status"], "accepted");
    let steps = all_steps(&delivery);
    assert!(
        steps.contains(&"waiting provider_unreachable".to_owned()),
        "{steps:?}"
    );
    assert_eq!(providers.repeats(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_accepted_without_a_database() {
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let Some(node) = Node::start(&providers, &receiver).await else {
        return;
    };
    let api = node.server.api();
    api.register(ANN, "phone", &ipad(1)).await;

    let away = node.outage.begin().await;
    let answer = api.post(MESSAGES, &message_to(ANN)).await;
    answer.header("retry-after");
    answer.refused(503, "unavailable");
    eventually("a node that is not ready", async || {
        let status = node.server.status("/health/ready").await;
        (status == Some(503)).then_some(())
    })
    .await;
    assert_eq!(node.server.status("/health/live").await, Some(200));
    tokio::time::sleep(Duration::from_secs(3)).await;
    drop(away);

    // With PostgreSQL, several parts of the node have noticed it.
    let output = node.server.output();
    let began = output.lines().filter(|line| {
        line.contains("an outage began") && line.contains(r#""subject":"the database"#)
    });
    assert_eq!(began.count(), 1, "{output}");

    let id = send_until_accepted(&api, "after", &message_to(ANN)).await;
    assert_eq!(api.finished(&id).await["status"], "accepted");
    eventually("a node that is ready", async || {
        let status = node.server.status("/health/ready").await;
        (status == Some(200)).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_that_is_away_gets_its_events_later() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    receiver.gate.close();
    let ids = [
        api.send(&message_to(ANN)).await,
        api.send(&message_to(BOB)).await,
    ];
    for id in &ids {
        api.finished(id).await;
    }

    receiver.gate.open();
    for id in &ids {
        receiver.event_of(id, "message.failed").await;
    }
}

/// Every message that was accepted has an end afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_can_be_away_at_once() {
    const COUNT: usize = 300;
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let Some(node) = Node::start(&providers, &receiver).await else {
        return;
    };
    let api = node.server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.register(ANN, "tablet", &android(1)).await;
    // The tablet gets more than Google allows for one device, which would add minutes of waiting.
    let limits = Limits {
        device_per_minute: None,
        ..Limits::default()
    };
    providers.behave(Behaviour {
        limits,
        ..Behaviour::default()
    });
    let message = with(message_to(ANN), json!({ "expires_in": 600 }));

    let sending = join_all((0..COUNT).map(async |number| {
        tokio::time::sleep(Duration::from_millis(number as u64 * 20)).await;
        send_until_accepted(&api, &format!("message-{number}"), &message).await
    }));
    let trouble = async {
        let second = Duration::from_secs(1);
        tokio::time::sleep(second).await;
        providers.apns.close();
        providers.fcm.close();
        tokio::time::sleep(second).await;
        receiver.gate.close();
        let away = node.outage.begin().await;
        tokio::time::sleep(second).await;
        providers.fcm.open();
        tokio::time::sleep(second).await;
        drop(away);
        receiver.gate.open();
        providers.apns.open();
    };
    let (ids, ()) = tokio::join!(sending, trouble);

    for id in &ids {
        let message = api.finished_within(Duration::from_secs(120), id).await;
        assert_eq!(message["accepted"], 2, "{message}");
        assert_eq!(list(&message["deliveries"]).len(), 2);
    }
    let accepted = providers.accepted(Service::Apns).len() + providers.accepted(Service::Fcm).len();
    println!(
        "{accepted} pushes for {} deliveries, {} repeats",
        2 * COUNT,
        providers.repeats()
    );
    assert!(accepted >= 2 * COUNT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_campaign_survives_a_database_outage() {
    const DEVICES: u32 = 20;
    let providers = Providers::start().await;
    providers.behave(Behaviour {
        delay_ms: 20..=60,
        ..Behaviour::default()
    });
    let receiver = WebhookReceiver::start().await;
    let Some(node) = Node::start_with(&providers, &receiver, |config| {
        config.webhook("main", &receiver, &["campaign.*"])
    })
    .await
    else {
        return;
    };
    let api = node.server.api();
    for i in 1..=DEVICES {
        api.register(&format!("db-cmp-{i:02}"), "phone", &ipad(i))
            .await;
    }

    let body = json!({
        "name": "DB outage campaign",
        "audience": "everyone",
        "title": "Outage check",
        "text": "Should finish after DB recovers",
        "speed": 300,
    });
    let id = text(&api.post(CAMPAIGNS, &body).await.expect(202)["id"]).to_owned();
    providers.wait_for(Service::Apns, 1).await;

    let away = node.outage.begin().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    drop(away);

    let finished = within(
        Duration::from_secs(60),
        "campaign finishes after database outage",
        async || {
            let view = api.get(&format!("{CAMPAIGNS}/{id}")).await;
            if view.status != 200 {
                return None;
            }
            (view.body["status"] == "finished").then_some(view.body)
        },
    )
    .await;
    assert_eq!(finished["counts"]["devices"], DEVICES);
    assert_eq!(finished["counts"]["failed"], 0);
    assert_eq!(finished["counts"]["stopped"], 0);
    assert!(finished["counts"]["accepted"].as_u64().unwrap() >= u64::from(DEVICES));

    let accepted = providers.accepted(Service::Apns);
    let reached: HashSet<&str> = accepted.iter().map(|push| push.device.as_str()).collect();
    for i in 1..=DEVICES {
        assert!(
            reached.contains(apns_token(i).as_str()),
            "missing device {i} after database outage"
        );
    }
    assert!(providers.repeats() <= u64::from(DEVICES));

    let event = receiver.event_of(&id, "campaign.finished").await;
    assert_eq!(event["failed"], 0);
    assert_eq!(event["stopped"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_throttling_recovers_and_short_lived_messages_expire_with_webhook() {
    let (_database, providers, receiver, server) = start_server().await;
    let api = server.api();
    api.register(ANN, "phone", &android(1)).await;
    api.register(BOB, "phone", &android(2)).await;

    let throttled = Answer::new(429)
        .json(&json!({ "error": { "status": "RESOURCE_EXHAUSTED" } }))
        .retry_after(3);
    providers.follow([Rule::answer(Service::Fcm, throttled)]);

    let waiting_id = api
        .send(&with(message_to(ANN), json!({ "expires_in": 60 })))
        .await;
    let waiting = api.has_status(&waiting_id, "waiting").await;
    let waiting_delivery = only_delivery(&waiting);
    let wait_entry = story(&waiting_delivery)
        .into_iter()
        .find(|entry| entry["reason"]["code"] == "provider_throttled")
        .unwrap_or_else(|| panic!("expected provider_throttled in {waiting_delivery}"));
    assert!(!text(&wait_entry["reason"]["sentence"]).is_empty());

    // A short-lived message cannot wait out the throttle window and fails/expires with a webhook.
    let short_id = api
        .send(&with(message_to(BOB), json!({ "expires_in": 1 })))
        .await;
    let short_finished = api.finished(&short_id).await;
    let short_status = text(&short_finished["status"]);
    assert!(
        ["expired", "failed"].contains(&short_status),
        "{short_finished}"
    );
    let short_delivery = only_delivery(&short_finished);
    let terminal = story(&short_delivery).into_iter().last().unwrap();
    assert!(!text(&terminal["reason"]["code"]).is_empty());
    assert!(!text(&terminal["reason"]["sentence"]).is_empty());
    receiver
        .event_of(&short_id, &format!("message.{short_status}"))
        .await;

    // Provider recovers; the waiting message is delivered cleanly.
    providers.behave(Behaviour::default());
    let recovered = api
        .finished_within(Duration::from_secs(30), &waiting_id)
        .await;
    assert_eq!(recovered["status"], "accepted", "{recovered}");
    let delivery = only_delivery(&recovered);
    assert!(
        all_steps(&delivery).contains(&"waiting provider_throttled".to_owned()),
        "{delivery}"
    );
    assert_eq!(providers.accepted_of(&waiting_id).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_retries_with_backoff_and_delivers_after_recovery() {
    let (_database, _providers, receiver, server) = start_server().await;
    let api = server.api();
    receiver.reply_with(Reply::status(500));

    let id = api.send(&message_to(BOB)).await;
    api.finished(&id).await;

    receiver.tries(1).await;
    let first = eventually("first waiting webhook batch", async || {
        let page = api
            .get(&format!("{EVENT_BATCHES}?status=waiting"))
            .await
            .expect(200);
        list(&page["event_batches"])
            .first()
            .filter(|batch| batch["tries"] == 1)
            .cloned()
    })
    .await;
    assert_eq!(first["last_error"], "status 500");
    let first_due = time(&first["due_at"]);

    receiver.tries(2).await;
    let second = eventually("second waiting webhook batch", async || {
        let page = api
            .get(&format!("{EVENT_BATCHES}?status=waiting"))
            .await
            .expect(200);
        list(&page["event_batches"])
            .first()
            .filter(|batch| batch["tries"] == 2)
            .cloned()
    })
    .await;
    let second_due = time(&second["due_at"]);
    let backoff_gap = second_due.duration_since(first_due).as_secs_f64();
    assert!(
        backoff_gap >= 6.0,
        "expected growing backoff between tries 1 and 2, got {backoff_gap}s"
    );

    receiver.reply_with(Reply::status(204));
    assert_eq!(receiver.tries(3).await.len(), 3);
    assert_eq!(receiver.events("message.failed").len(), 1);
    eventually("webhook queue empty after recovery", async || {
        let page = api.get(EVENT_BATCHES).await.expect(200);
        list(&page["event_batches"]).is_empty().then_some(())
    })
    .await;
}
