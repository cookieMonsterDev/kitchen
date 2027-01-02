//! The API that tells benchmarks what arrived, and the simulator what to do.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::Value;

use super::sim::{
    Simulator,
    behaviour::Behaviour,
    record::{Counts, Recorded},
    subscription::Subscription,
};

const MAX_SUBSCRIPTIONS: u64 = 10_000;

pub fn router(simulator: Arc<Simulator>) -> Router {
    Router::new()
        .route("/requests", get(requests).delete(forget))
        .route("/counts", get(counts))
        .route("/behaviour", put(set_behaviour))
        .route("/subscriptions", get(subscriptions))
        .with_state(simulator)
}

async fn requests(State(simulator): State<Arc<Simulator>>) -> Json<Vec<Recorded>> {
    Json(simulator.records().requests())
}

async fn forget(State(simulator): State<Arc<Simulator>>) -> StatusCode {
    simulator.records().clear();
    StatusCode::NO_CONTENT
}

async fn counts(State(simulator): State<Arc<Simulator>>) -> Json<Counts> {
    Json(simulator.records().counts())
}

async fn set_behaviour(
    State(simulator): State<Arc<Simulator>>,
    Json(behaviour): Json<Behaviour>,
) -> StatusCode {
    simulator.set_behaviour(behaviour);
    StatusCode::NO_CONTENT
}

/// Subscriptions of browsers, as these would send them to the backend of an app.
#[derive(Deserialize)]
struct Wanted {
    /// The address of the push service, such as `https://push.example`.
    origin: String,
    #[serde(default)]
    first: u64,
    count: u64,
}

async fn subscriptions(Query(wanted): Query<Wanted>) -> Json<Vec<Value>> {
    let numbers = (wanted.first..).take(wanted.count.min(MAX_SUBSCRIPTIONS) as usize);
    Json(
        numbers
            .map(|number| Subscription(number).to_json(&wanted.origin))
            .collect(),
    )
}
