use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use super::{
    Api, admission::Caller, devices::DeviceView, error::ApiError, id::Names,
    message_request::MAX_ID_BYTES, request::check_name,
};
use crate::config::Permission;

#[derive(Serialize)]
struct UserView<'a> {
    user: &'a str,
    devices: Vec<DeviceView<'a>>,
}

/// All devices of a user, removed ones too. Users are not stored, so one that nobody knows is one
/// without devices.
pub async fn read(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersRead)?;
    let app = &api.app(&app)?.name;
    let devices = api.node.ask(api.node.store.devices(app, &user)).await?;
    let view = UserView {
        user: &user,
        devices: devices.iter().map(DeviceView::from).collect(),
    };
    Ok(Json(view).into_response())
}

#[derive(Serialize)]
struct Erasing {
    status: &'static str,
}

/// Deletes the devices now, and the rest soon.
pub async fn erase(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersErase)?;
    let app = &api.app(&app)?.name;
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    api.node.erase(app, &user).await?;
    let status = Json(Erasing { status: "erasing" });
    Ok((StatusCode::ACCEPTED, status).into_response())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::testing::TestApi;

    const PATH: &str = "/v1/apps/shop/users/ann";
    const DEVICE: &str = "/v1/apps/shop/users/ann/devices/phone";

    #[tokio::test]
    async fn shows_the_devices_of_a_user_until_the_user_is_erased() {
        let api = TestApi::new().await;
        let nobody = json!({ "user": "ann", "devices": [] });
        let answer = api.call("GET", PATH).await;
        assert_eq!((answer.status, &answer.body), (StatusCode::OK, &nobody));

        let device = json!({ "platform": "android", "address": { "fcm": { "token": "a" } } });
        let answer = api.send_json("PUT", DEVICE, device).await;
        assert_eq!(answer.status, StatusCode::CREATED);
        let device = api.call("GET", DEVICE).await.body;
        let answer = api.call("GET", PATH).await;
        assert_eq!(answer.body, json!({ "user": "ann", "devices": [device] }));

        let answer = api.call("DELETE", PATH).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        assert_eq!(answer.body, json!({ "status": "erasing" }));
        assert_eq!(api.call("GET", PATH).await.body, nobody);

        let long = format!("/v1/apps/shop/users/{}", "x".repeat(256));
        let answer = api.call("DELETE", &long).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
        api.node.store.close().await;
        for method in ["GET", "DELETE"] {
            let answer = api.call(method, PATH).await;
            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[tokio::test]
    async fn reading_and_erasing_have_permissions_of_their_own() {
        for (allowed, method, refused) in [
            (Permission::UsersRead, "GET", "DELETE"),
            (Permission::UsersErase, "DELETE", "GET"),
        ] {
            let api = TestApi::with_permissions([allowed]).await;
            assert!(api.call(method, PATH).await.status.is_success());
            let answer = api.call(refused, PATH).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN);
            let answer = api.call(method, "/v1/apps/bare/users/ann").await;
            assert_eq!(answer.code(), "unknown_app");
        }
    }
}
