//! Registers the devices with sous-push.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use http::{Request, header};
use serde_json::Value;
use tokio::{task::JoinSet, time::sleep};

use crate::{
    client::{Client, Protocol},
    devices::{Provider, registration, user},
    options::Options,
    simulator::{MAX_SUBSCRIPTIONS, Simulator},
    target::API_KEY,
};

/// Where the browsers of a benchmark have subscribed.
const PUSH_SERVICE: &str = "https://updates.push.services.mozilla.com";

const START_ATTEMPTS: usize = 600;

pub async fn register_devices(options: &Options) -> anyhow::Result<()> {
    wait_until_ready(&options.server).await?;
    let simulator = Simulator::new(&options.control)?;
    let provider = options.provider;
    let mut first = 0;
    while first < options.devices {
        let count = MAX_SUBSCRIPTIONS.min(options.devices - first);
        let subscriptions = match provider {
            Provider::WebPush => simulator.subscriptions(PUSH_SERVICE, first, count).await?,
            Provider::Apns | Provider::Fcm => Vec::new(),
        };
        let registrations = (first..first + count).zip(0..).map(|(number, index)| {
            (
                number,
                registration(provider, number, subscriptions.get(index)),
            )
        });
        register(options, registrations.collect()).await?;
        first += count;
        eprintln!("{first} of {} devices are registered", options.devices);
    }
    Ok(())
}

pub async fn wait_until_ready(server: &str) -> anyhow::Result<()> {
    let client = reqwest::Client::builder().no_proxy().build()?;
    let url = format!("http://{server}/health/ready");
    for _ in 0..START_ATTEMPTS {
        let answer = client.get(&url).send().await;
        if answer.is_ok_and(|answer| answer.status().is_success()) {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("the server did not become ready")
}

async fn register(options: &Options, registrations: Vec<(u64, Value)>) -> anyhow::Result<()> {
    let registrations = Arc::new(registrations);
    let next = Arc::new(AtomicU64::new(0));
    let mut workers = JoinSet::new();
    for _ in 0..options.connections {
        let (registrations, next) = (Arc::clone(&registrations), Arc::clone(&next));
        let (server, app) = (options.server.clone(), options.app.clone());
        workers.spawn(async move {
            let mut client = Client::new(&server, Protocol::Http1);
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed) as usize;
                let Some((number, registration)) = registrations.get(index) else {
                    return anyhow::Ok(());
                };
                let body = registration.to_string().into_bytes();
                let user = user(*number);
                let request = Request::put(format!("/v1/apps/{app}/users/{user}/devices/phone"))
                    .header(header::HOST, &server)
                    .header(header::AUTHORIZATION, format!("Bearer {API_KEY}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, body.len());
                let answer = client.send(request.body(body)?).await?;
                if !answer.status.is_success() {
                    let body = String::from_utf8_lossy(&answer.body).into_owned();
                    bail!("a registration was refused with {}: {body}", answer.status);
                }
            }
        });
    }
    while let Some(worker) = workers.join_next().await {
        worker.context("a worker panicked")??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Mutex};

    use axum::{
        Json, Router,
        extract::{Path, Query, State},
        http::StatusCode,
        routing::{get, put},
    };
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;

    type Registered = Arc<Mutex<BTreeMap<String, Value>>>;

    async fn subscribe(Query(wanted): Query<BTreeMap<String, String>>) -> Json<Vec<Value>> {
        let number = |name: &str| wanted[name].parse::<u64>().unwrap();
        let numbers = number("first")..number("first") + number("count");
        let subscriptions = numbers.map(|number| {
            let endpoint = format!("{}/{number}", wanted["origin"]);
            json!({ "endpoint": endpoint, "keys": {} })
        });
        Json(subscriptions.collect())
    }

    async fn store(
        State(registered): State<Registered>,
        Path(user): Path<String>,
        Json(registration): Json<Value>,
    ) -> StatusCode {
        registered.lock().unwrap().insert(user, registration);
        StatusCode::CREATED
    }

    #[tokio::test]
    async fn each_user_gets_the_device_of_the_same_number() {
        let registered = Registered::default();
        let router = Router::new()
            .route("/health/ready", get(StatusCode::OK))
            .route("/subscriptions", get(subscribe))
            .route("/v1/apps/bench/users/{user}/devices/phone", put(store))
            .with_state(Arc::clone(&registered));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());

        let arguments = format!(
            "prepare --server {address} --control {address} --provider web-push --devices 30"
        );
        let arguments = arguments.split_whitespace().map(str::to_owned);
        let options = Options::from_arguments(arguments).unwrap();
        register_devices(&options).await.unwrap();

        let registered = registered.lock().unwrap();
        assert_eq!(registered.len(), 30);
        for number in 0..30 {
            let address = &registered[&user(number)]["address"]["web_push"];
            assert_eq!(address["endpoint"], format!("{PUSH_SERVICE}/{number}"));
        }
    }
}
