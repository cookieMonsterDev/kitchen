//! Services that are away for a while, alone and together.

use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{Value, json};

use crate::{
    sim::behaviour::{Behaviour, Limits, Service},
    support::{
        ANN, Api, BOB, Database, Providers, Server, ServerConfig, WebhookReceiver, all_steps,
        android, eventually, ipad, list, message_to, only_delivery, start_server, text, with,
    },
};

const MESSAGES: &str = "/v1/apps/shop/messages";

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
        let database = Database::new();
        let config = ServerConfig::new(&database, providers, receiver).set("LEASE_SECONDS", 5);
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
