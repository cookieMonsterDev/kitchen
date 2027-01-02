//! The HTTP API. The API reference in sous-docs describes it for callers.

mod activities;
mod admission;
mod audience_request;
mod campaigns;
mod client_tokens;
mod confirm;
mod cors;
mod device_request;
mod devices;
pub mod error;
mod events;
mod health;
mod id;
mod import;
mod lists;
mod message_request;
mod messages;
mod node;
mod preferences;
mod preview;
mod providers;
mod read;
mod receipts;
mod refusable_body;
mod request;
mod room;
mod segments;
mod socket;
mod status;
mod templates;
#[cfg(test)]
mod testing;
mod times;
mod topics;
mod track;
mod user_limits;
mod users;
mod why;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    middleware::from_fn_with_state,
    routing::{get, options, post, put},
};

use crate::{
    config::{ApiKey, App, Apps},
    telemetry::Telemetry,
    transport::AddressPolicy,
};
use admission::{Admission, admit, admit_client};
use client_tokens::ClientTokens;
use error::ApiError;

pub use node::Node;
pub use room::Room;

const CLIENT_DEVICES: &str = "/v1/client/devices";
const CLIENT_DEVICE: &str = "/v1/client/devices/{device}";
const CLIENT_DEVICE_CONFIRM: &str = "/v1/client/devices/{device}/confirm";
const CLIENT_ACTIVITY_START_TOKEN: &str =
    "/v1/client/devices/{device}/activity-start-tokens/{kind}";
const CLIENT_ACTIVITY: &str = "/v1/client/devices/{device}/activities/{name}";
const CLIENT_TOPICS: &str = "/v1/client/topics/{topic}";
const CLIENT_PREFERENCES: &str = "/v1/client/preferences";
const CLIENT_READ: &str = "/v1/client/read";
const CLIENT_TRACK: &str = "/v1/client/track";

pub struct ApiConfig {
    pub node: Node,
    pub apps: Apps,
    pub api_keys: Vec<ApiKey>,
    pub addresses: AddressPolicy,
    /// Tells whether the records of a message that is not known may have been deleted.
    pub retention: Duration,
    pub max_concurrent_requests: u32,
    /// [`Room::for_bodies`]. The metrics read it too.
    pub body_memory: Arc<Room>,
    pub telemetry: Telemetry,
}

/// What the handlers share.
struct Api {
    node: Node,
    apps: Apps,
    addresses: AddressPolicy,
    retention: Duration,
    admission: Admission,
    client_tokens: ClientTokens,
}

impl Api {
    /// An app that the caller may use.
    fn app(&self, name: &str) -> Result<&Arc<App>, ApiError> {
        self.apps.get(name).ok_or_else(ApiError::unknown_app)
    }
}

impl From<&ApiConfig> for Api {
    fn from(config: &ApiConfig) -> Self {
        Self {
            client_tokens: ClientTokens::new(&config.apps),
            node: config.node.clone(),
            apps: config.apps.clone(),
            addresses: config.addresses.clone(),
            retention: config.retention,
            admission: Admission::new(
                &config.api_keys,
                config.max_concurrent_requests,
                Arc::clone(&config.body_memory),
            ),
        }
    }
}

pub fn router(config: ApiConfig) -> Router {
    let api = Arc::new(Api::from(&config));
    let routes = Router::new()
        .nest("/v1/apps/{app}", app_routes())
        .route("/v1/event-batches", get(events::list))
        .route("/v1/event-batches/{id}/redeliver", post(events::redeliver))
        // Covers only the routes above: probes and custom-signed/tokenless routes sit outside it.
        .route_layer(from_fn_with_state(Arc::clone(&api), admit))
        .merge(client_routes().route_layer(from_fn_with_state(Arc::clone(&api), admit_client)))
        .merge(public_routes(&api))
        .merge(preflight_routes());
    let health = Router::new()
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .with_state(config.node);
    config
        .telemetry
        .record_requests(routes)
        .with_state(api)
        .merge(health)
        .fallback(async || ApiError::not_found("no such path"))
        .method_not_allowed_fallback(async || ApiError::method_not_allowed())
}

fn app_routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/messages", get(messages::list).post(messages::send))
        .route("/messages/batch", post(messages::send_batch))
        .route("/messages/preview", post(preview::preview))
        .route("/messages/{id}", get(messages::read))
        .route("/messages/{id}/deliveries", get(messages::deliveries))
        .route("/messages/{id}/users/{user}", get(why::why))
        .route("/messages/{id}/cancel", post(messages::cancel))
        .route("/users/{user}", get(users::read).delete(users::erase))
        .route("/users/{user}/devices", post(devices::create))
        .route(
            "/users/{user}/devices/{device}",
            get(devices::read).put(devices::put).delete(devices::delete),
        )
        .route("/providers", get(providers::list))
        .merge(topics::routes())
        .merge(segments::routes())
        .merge(campaigns::routes())
        .merge(import::routes())
        .merge(preferences::routes())
        .merge(templates::routes())
        .merge(activities::routes())
        .merge(status::routes())
        .merge(read::routes())
}

/// What an app may do itself, with the token of its user.
fn client_routes() -> Router<Arc<Api>> {
    Router::new()
        .route(CLIENT_DEVICES, post(devices::create_own))
        .route(
            CLIENT_DEVICE,
            put(devices::put_own).delete(devices::delete_own),
        )
        .merge(topics::client_routes())
        .merge(preferences::client_routes())
        .merge(activities::client_routes())
        .merge(read::client_routes())
        .merge(confirm::client_routes())
        .merge(socket::client_routes())
}

/// Endpoints authenticated by tracking tokens or external provider signatures, mounted outside API
/// key and client-token middleware.
fn public_routes(api: &Arc<Api>) -> Router<Arc<Api>> {
    Router::new()
        .merge(track::public_routes(Arc::clone(api)))
        .merge(status::public_routes(Arc::clone(api)))
        .merge(receipts::public_routes(Arc::clone(api)))
}

/// The questions of browsers before these requests, which have no token.
fn preflight_routes() -> Router<Arc<Api>> {
    Router::new()
        .route(CLIENT_DEVICES, options(cors::preflight))
        .route(CLIENT_DEVICE, options(cors::preflight))
        .route(CLIENT_DEVICE_CONFIRM, options(cors::preflight))
        .route(CLIENT_ACTIVITY_START_TOKEN, options(cors::preflight))
        .route(CLIENT_ACTIVITY, options(cors::preflight))
        .route(CLIENT_TOPICS, options(cors::preflight))
        .route(CLIENT_PREFERENCES, options(cors::preflight))
        .route(CLIENT_READ, options(cors::preflight))
        .route(CLIENT_TRACK, options(cors::preflight))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::testing::TestApi;

    #[tokio::test]
    async fn answers_without_a_key_only_to_probes() {
        let api = TestApi::new().await;
        let live = api.without_key("GET", "/health/live").await;
        assert_eq!(live.status, StatusCode::OK);
        let unknown = api.without_key("GET", "/v2").await;
        assert_eq!(unknown.status, StatusCode::NOT_FOUND);
        let expected = json!({ "error": { "code": "not_found", "message": "no such path" } });
        assert_eq!(unknown.body, expected);
        let wrong_method = api.without_key("POST", "/health/live").await;
        assert_eq!(wrong_method.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(wrong_method.code(), "method_not_allowed");
    }

    #[tokio::test]
    async fn is_ready_while_the_node_is() {
        let api = TestApi::new().await;
        let ready = api.without_key("GET", "/health/ready").await;
        assert_eq!(ready.status, StatusCode::OK);
        api.node.store.close().await;
        let not_ready = api.without_key("GET", "/health/ready").await;
        assert_eq!(not_ready.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(not_ready.code(), "unavailable");
        assert_eq!(not_ready.message(), "the database cannot be read");
    }
}
