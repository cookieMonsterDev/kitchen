//! What a message costs: the statements of the running server, counted in its log. A test and not a
//! benchmark, so that CI notices when it changes.

// The end-to-end tests use more of what they share with this.
#![allow(dead_code, unused_imports)]

#[path = "costs/mod.rs"]
mod features;
#[path = "../simulator/sim/mod.rs"]
mod sim;
#[path = "../tests/e2e/support/mod.rs"]
mod support;

use std::{collections::BTreeSet, time::Duration};

use serde_json::{Value, json};
use tokio::time::sleep;

use support::{
    ALL_EVENTS, ANN, Database, Feature, Providers, Server, ServerConfig, WebhookReceiver,
    eventually, ipad, message_to, with,
};

/// One to accept a message, one to load its devices, four to record the result, and one for the end
/// of the event batch.
const STATEMENTS_OF_ONE_MESSAGE: usize = 7;

const MANY: usize = 1000;

/// The tables that a message or optional feature can change or read. The others are the
/// housekeeping of a node.
const TABLES: [&str; 15] = [
    "open_messages",
    "waiting",
    "deliveries",
    "idempotency_keys",
    "event_batches",
    "devices",
    "subscriptions",
    "segments",
    "campaigns",
    "campaign_parts",
    "campaign_counts",
    "campaign_tracking",
    "users",
    "user_counters",
    "activities",
];

/// All statements so far that found or changed something for a message.
fn statements(server: &Server) -> Vec<String> {
    let output = server.output();
    let entries = output.lines().filter_map(|line| {
        // The last line can be incomplete.
        let entry: Value = serde_json::from_str(line).ok()?;
        (entry["target"] == "sqlx::query").then_some(entry)
    });
    let statements = entries.filter_map(|entry| {
        let rows = ["rows_affected", "rows_returned"].map(|name| entry[name].as_u64());
        let statement = ["db.statement", "summary"].map(|name| entry[name].as_str());
        let statement = statement
            .into_iter()
            .flatten()
            .find(|text| !text.is_empty())?;
        let is_about_messages = TABLES.iter().any(|table| statement.contains(table));
        // From time to time, a node measures the queues and looks when something is due.
        let is_look = ["count(", "min(due_at)"]
            .iter()
            .any(|text| statement.contains(text));
        let has_effect = rows.into_iter().flatten().sum::<u64>() > 0;
        (is_about_messages && has_effect && !is_look).then(|| statement.trim().to_owned())
    });
    statements.collect()
}

/// Sends so many messages in one request, and returns the statements until all is done.
async fn cost_of(count: usize, server: &Server, receiver: &WebhookReceiver) -> Vec<String> {
    let message = with(message_to(ANN), json!({ "replace_key": null }));
    let batch = json!({ "messages": vec![message; count] });
    let api = server.api();
    let request = async {
        let accepted = api.post("/v1/apps/shop/messages/batch", &batch).await;
        accepted.expect(202);
    };
    cost_of_request(request, count, server, receiver).await
}

/// The statements of a request until so many messages have ended.
async fn cost_of_request(
    request: impl Future<Output = ()>,
    count: usize,
    server: &Server,
    receiver: &WebhookReceiver,
) -> Vec<String> {
    let before = statements(server).len();
    let ends_before = receiver.events("message.accepted").len();
    request.await;

    // Asking the server would add statements.
    eventually("all events", async || {
        let ends = receiver.events("message.accepted").len() - ends_before;
        (ends == count).then_some(())
    })
    .await;
    let mut after = statements(server);
    loop {
        sleep(Duration::from_millis(500)).await;
        let now = statements(server);
        if now.len() == after.len() {
            return after.split_off(before);
        }
        after = now;
    }
}

/// Starts a server with `feature` turned on, registers one device for `ANN`, runs a warmup
/// message, and returns the SQL statements executed while `request` runs until `count` messages
/// end. Used by per-feature cost checks under `benches/costs/`.
pub async fn cost_of_feature<F, Fut>(feature: Feature, count: usize, request: F) -> Vec<String>
where
    F: FnOnce(support::Api) -> Fut,
    Fut: Future<Output = ()>,
{
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .turn_on(feature)
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    cost_of(1, &server, &receiver).await;
    cost_of_request(request(api), count, &server, &receiver).await
}

fn kinds(statements: &[String]) -> BTreeSet<&str> {
    statements.iter().map(String::as_str).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_messages_need_hardly_more_statements_than_one() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let config = ServerConfig::new(&database, &providers, &receiver);
    let server = config.webhook("main", &receiver, ALL_EVENTS).start().await;
    server.api().register(ANN, "phone", &ipad(1)).await;
    cost_of(1, &server, &receiver).await;

    let one = cost_of(1, &server, &receiver).await;
    let many = cost_of(MANY, &server, &receiver).await;

    println!("{} for one, {} for {MANY}", one.len(), many.len());
    assert!(one.len() <= STATEMENTS_OF_ONE_MESSAGE, "{one:#?}");
    assert_eq!(kinds(&many), kinds(&one));
    // They end at different times, so their results are not all in one transaction.
    assert!(many.len() <= MANY / 10, "{}", many.len());
}

/// The limits of an API key look for the `Idempotency-Key` of a request only when they refuse it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_costs_nothing_until_it_refuses() {
    let database = Database::new();
    let providers = Providers::start().await;
    let receiver = WebhookReceiver::start().await;
    let server = ServerConfig::new(&database, &providers, &receiver)
        .webhook("main", &receiver, ALL_EVENTS)
        .limit_api_key("messages_per_user_per_minute = 2\nrecipients_per_second = 1000")
        .start()
        .await;
    let api = server.api();
    api.register(ANN, "phone", &ipad(1)).await;
    cost_of(1, &server, &receiver).await;

    let message = message_to(ANN);
    let first = async { _ = api.send_with_key("order-1", &message).await.expect(202) };
    let first = cost_of_request(first, 1, &server, &receiver).await;
    // One more to store the key.
    assert!(first.len() <= STATEMENTS_OF_ONE_MESSAGE + 1, "{first:#?}");
    let reads = |statement: &&String| {
        statement.starts_with("SELECT") && statement.contains("idempotency_keys")
    };
    assert_eq!(first.iter().find(reads), None);

    let again = async { _ = api.send_with_key("order-1", &message).await.expect(200) };
    let again = cost_of_request(again, 0, &server, &receiver).await;
    assert_eq!(again.iter().filter(reads).count(), 1, "{again:#?}");
    assert_eq!(again.len(), 1, "{again:#?}");
    let new = async { _ = api.send_with_key("order-2", &message).await.expect(429) };
    let new = cost_of_request(new, 0, &server, &receiver).await;
    assert!(new.len() <= 1, "{new:#?}");
}

/// Nobody pays for what they do not use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_another_app_uses_costs_nothing() {
    let providers = Providers::start().await;
    let mut costs = Vec::new();
    for has_other_app in [false, true] {
        let database = Database::new();
        let receiver = WebhookReceiver::start().await;
        let mut config = ServerConfig::new(&database, &providers, &receiver)
            .webhook("main", &receiver, ALL_EVENTS);
        if has_other_app {
            let other = providers.app().set("", "webhook", "main").set(
                "categories.orders",
                "name",
                "Orders",
            );
            config = config.app("other", other);
        }
        let server = config.start().await;
        server.api().register(ANN, "phone", &ipad(1)).await;
        cost_of(1, &server, &receiver).await;
        costs.push(cost_of(1, &server, &receiver).await);
    }
    assert_eq!(costs[0], costs[1]);
}
