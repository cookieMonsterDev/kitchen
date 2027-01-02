//! Starting and stopping a node.

use std::time::Duration;

use serde_json::json;

use crate::{
    sim::behaviour::{Behaviour, Service},
    support::{
        ANN, Database, Providers, ServerConfig, Signal, WebhookReceiver, eventually, ipad, list,
        message_to, only_delivery, run_to_exit, steps, text,
    },
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_mistakes_in_the_configuration_are_shown_together() {
    let secret = "a-secret-that-nobody-may-see";
    let apps =
        format!("[shop.apns]\nkey = \"{secret}\"\n[shop.fcm]\nservice_account = \"{secret}\"");
    let output = run_to_exit(&[
        ("DATABASE_PATH", "relative.db"),
        ("APPS", &apps),
        ("API_KEYS", &format!("[backend]\nsecret = \"{secret}\"")),
        ("LEASE_SECONDS", "1"),
        ("RETENTION_DAYS", "never"),
    ]);

    assert_eq!(output.status.code(), Some(1));
    let output = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    for name in [
        "DATABASE_PATH",
        "APPS",
        "API_KEYS",
        "LEASE_SECONDS",
        "RETENTION_DAYS",
    ] {
        assert!(
            output.contains(&format!("SOUS_PUSH_{name}")),
            "{name}: {output}"
        );
    }
    assert!(!output.contains(secret), "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_finishes_what_it_has_sent_before_it_stops() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.clone().start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.deliver(&message_to(ANN)).await;
    providers.behave(Behaviour {
        delay_ms: 1500..=1500,
        ..Behaviour::default()
    });

    let batch = json!({ "messages": vec![message_to(ANN); 10] });
    let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
    let accepted = accepted.expect(202);
    tokio::time::sleep(Duration::from_millis(500)).await;
    server.stop();

    let server = config.start().await;
    for message in list(&accepted["messages"]) {
        let message = server.api().finished(text(&message["id"])).await;
        assert_eq!(message["status"], "accepted");
    }
    assert_eq!(providers.repeats(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_gives_back_what_was_not_sent() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver)
        .set("SHUTDOWN_TIMEOUT_SECONDS", 2)
        .shop(|shop| shop.set("apns", "max_connections", 1));
    let server = config.clone().start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    providers.behave(Behaviour {
        delay_ms: 1000..=1000,
        streams: 1,
        ..Behaviour::default()
    });
    let batch = json!({ "messages": vec![message_to(ANN); 20] });
    let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
    let accepted = accepted.expect(202);
    let took = server.stop();
    assert!(took < Duration::from_secs(10), "{took:?}");

    providers.behave(Behaviour::default());
    let server = config.start().await;
    let mut restarted = 0;
    for message in list(&accepted["messages"]) {
        let message = server.api().finished(text(&message["id"])).await;
        assert_eq!(message["status"], "accepted");
        let steps = [steps(&message), steps(&only_delivery(&message))].concat();
        restarted += usize::from(steps.contains(&"waiting server_restarted".to_owned()));
    }
    assert!(restarted >= 10, "{restarted}");
    assert_eq!(providers.repeats(), 0);
    assert_eq!(providers.accepted(Service::Apns).len(), 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_stops_takes_no_new_requests() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    providers.behave(Behaviour {
        delay_ms: 3000..=3000,
        ..Behaviour::default()
    });
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.start().await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    api.send(&message_to(ANN)).await;
    eventually("a request to Apple", async || {
        let providers = api.providers().await;
        let mut providers = list(&providers["providers"]).iter();
        let has_begun = providers.any(|provider| provider["in_flight"] == 1);
        has_begun.then_some(())
    })
    .await;

    server.signal(Signal::Terminate);
    eventually("the end of the listener", async || {
        let status = server.status("/health/ready").await;
        status.is_none().then_some(())
    })
    .await;
    // It still runs, because the message is not finished.
    assert!(providers.accepted(Service::Apns).is_empty());
}
