//! Direct WebSocket connection endpoint (`GET /v1/client/socket`).

use std::sync::Arc;

use axum::{
    Extension, Router,
    extract::{
        State,
        ws::{WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    },
    response::{IntoResponse, Response},
    routing::get,
};

use super::{
    Api,
    client_tokens::{Client, ClientScope},
    error::ApiError,
    message_request::MAX_ID_BYTES,
    request::check_name,
};
use crate::{config::Feature, socket::connection::ConnectionOptions};

const CLIENT_SOCKET: &str = "/v1/client/socket";

/// Small per-socket buffers keep 5,000 idle sockets well within the server memory target.
const READ_BUFFER_BYTES: usize = 4 * 1024;
const WRITE_BUFFER_BYTES: usize = 4 * 1024;
const MAX_WRITE_BUFFER_BYTES: usize = 16 * 1024;
/// Clients only send `{"received":"msg_..."}` (~56 bytes) and control frames.
const MAX_INCOMING_MESSAGE_BYTES: usize = 1024;

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new().route(CLIENT_SOCKET, get(connect))
}

async fn connect(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    let app = api.app(&client.app)?;
    let Some(direct) = app.direct else {
        return Err(ApiError::feature_off(
            "direct",
            &app.name,
            Feature::Direct.setting(),
        ));
    };
    if !client.can(ClientScope::Socket) {
        return Err(ApiError::forbidden(ClientScope::Socket.name()));
    }
    let Some(device) = client.device.as_deref().filter(|device| !device.is_empty()) else {
        return Err(ApiError::forbidden("a client token with a device claim"));
    };
    check_name("the ID of the user", &client.user, MAX_ID_BYTES)?;
    check_name("the ID of the device", device, MAX_ID_BYTES)?;

    let permit =
        api.node.sockets.try_reserve().ok_or_else(|| {
            ApiError::unavailable("the node has too many open direct connections")
        })?;

    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return Ok(rejection.into_response()),
    };

    let key = (app.name.clone(), client.user, Box::<str>::from(device));
    let options = ConnectionOptions::with_ping(direct.ping);
    let sockets = Arc::clone(&api.node.sockets);
    let store = api.node.store.clone();
    let dispatcher = Arc::clone(&api.node.dispatcher);
    let outages = Arc::clone(&api.node.database_outages);

    Ok(ws
        .read_buffer_size(READ_BUFFER_BYTES)
        .write_buffer_size(WRITE_BUFFER_BYTES)
        .max_write_buffer_size(MAX_WRITE_BUFFER_BYTES)
        .max_message_size(MAX_INCOMING_MESSAGE_BYTES)
        .max_frame_size(MAX_INCOMING_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            sockets.spawn_connection(socket, key, options, permit, store, dispatcher, outages);
        }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{body::Body, extract::Request, http::StatusCode};

    use super::*;
    use crate::{
        api::{ApiConfig, Room, admission::admit_checked_client, client_routes, testing::TestApi},
        config::{App, Config, DirectConfig},
        model::AppName,
        telemetry::Telemetry,
        testing::APP,
    };

    fn socket_client(scopes: &[ClientScope], device: Option<&str>) -> Client {
        Client {
            app: APP.into(),
            user: "ann".into(),
            device: device.map(Into::into),
            can_register: scopes.contains(&ClientScope::Devices),
            scopes: scopes.iter().copied().collect(),
        }
    }

    async fn client_api(direct_on: bool, client: Client) -> TestApi {
        let mut test = TestApi::with(|config| {
            if direct_on {
                let mut app = App::for_tests(APP);
                app.direct = Some(DirectConfig {
                    ping: Duration::from_secs(60),
                });
                config.apps.insert(AppName::from(APP), app.into());
            }
        })
        .await;
        let mut config = Config::for_tests("/unused".as_ref());
        if direct_on {
            let mut app = App::for_tests(APP);
            app.direct = Some(DirectConfig {
                ping: Duration::from_secs(60),
            });
            config.apps.insert(AppName::from(APP), app.into());
        }
        let api = Arc::new(Api::from(&ApiConfig {
            node: test.node.clone(),
            apps: config.apps,
            api_keys: config.api_keys,
            addresses: config.addresses,
            retention: config.retention,
            max_concurrent_requests: config.max_concurrent_requests,
            body_memory: Room::for_bodies(),
            telemetry: Telemetry::default(),
        }));
        let admit = async |State(api): State<Arc<Api>>,
                           Extension(client): Extension<Client>,
                           request: Request,
                           next: axum::middleware::Next| {
            admit_checked_client(&api, |_| Ok(client), request, next).await
        };
        test.router = client_routes()
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&api),
                admit,
            ))
            .layer(Extension(client))
            .with_state(api);
        test
    }

    #[tokio::test]
    async fn returns_feature_off_when_direct_is_disabled() {
        let api = client_api(
            false,
            socket_client(&[ClientScope::Socket], Some("linux-1")),
        )
        .await;
        let req = Request::get(CLIENT_SOCKET).body(Body::empty()).unwrap();
        let ans = api.send(req).await;
        assert_eq!(ans.status, StatusCode::CONFLICT);
        assert_eq!(ans.code(), "feature_off");
        assert!(
            ans.message().contains("apps.shop.direct"),
            "{}",
            ans.message()
        );
    }

    #[tokio::test]
    async fn rejects_missing_socket_scope_and_missing_device_claim() {
        // Missing `socket` scope.
        let api = client_api(
            true,
            socket_client(&[ClientScope::Devices], Some("linux-1")),
        )
        .await;
        let req = Request::get(CLIENT_SOCKET).body(Body::empty()).unwrap();
        let ans = api.send(req).await;
        assert_eq!(ans.status, StatusCode::FORBIDDEN);
        assert_eq!(ans.code(), "forbidden");
        assert!(ans.message().contains("socket"), "{}", ans.message());

        // Missing `device` claim in token.
        let api = client_api(true, socket_client(&[ClientScope::Socket], None)).await;
        let req = Request::get(CLIENT_SOCKET).body(Body::empty()).unwrap();
        let ans = api.send(req).await;
        assert_eq!(ans.status, StatusCode::FORBIDDEN);
        assert_eq!(ans.code(), "forbidden");
        assert!(ans.message().contains("device"), "{}", ans.message());
    }

    #[tokio::test]
    async fn non_upgrade_request_with_valid_token_gets_upgrade_rejection() {
        let api = client_api(true, socket_client(&[ClientScope::Socket], Some("linux-1"))).await;
        let req = Request::get(CLIENT_SOCKET).body(Body::empty()).unwrap();
        let response = tower::ServiceExt::oneshot(api.router.clone(), req)
            .await
            .unwrap();
        // Plain HTTP GET without Upgrade headers fails WebSocket extraction (400/426), not auth.
        assert!(
            response.status() == StatusCode::BAD_REQUEST
                || response.status() == StatusCode::UPGRADE_REQUIRED,
            "unexpected status: {}",
            response.status()
        );
    }
}
