//! UnifiedPush endpoint confirmation endpoint (`POST /v1/client/devices/{device}/confirm`).

use std::sync::Arc;

use axum::{Extension, Router, extract::State, http::StatusCode, routing::post};
use serde::Deserialize;

use super::{
    Api, CLIENT_DEVICE_CONFIRM,
    client_tokens::Client,
    error::ApiError,
    id::Names,
    request::{Text, UnreadRequest, check_text},
};
use crate::{config::Feature, store::ConfirmOutcome};

/// Confirmation bodies carry only `{"code": "..."}`.
const MAX_BODY_BYTES: usize = 4 * 1024;
const MAX_CODE_BYTES: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmRequest<'a> {
    #[serde(borrow)]
    code: Text<'a>,
}

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new().route(CLIENT_DEVICE_CONFIRM, post(confirm))
}

async fn confirm(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names(device): Names<String>,
    request: UnreadRequest,
) -> Result<StatusCode, ApiError> {
    if !client.can_register {
        return Err(ApiError::forbidden("devices"));
    }
    if client.device.as_deref().is_some_and(|only| only != device) {
        return Err(ApiError::other_device());
    }
    check_text("the ID of the user", &client.user)?;
    check_text("the ID of the device", &device)?;

    let app = api.app(&client.app)?;
    let Some(unified_push) = &app.unified_push else {
        return Err(ApiError::feature_off(
            "unified_push",
            &app.name,
            Feature::UnifiedPush.setting(),
        ));
    };
    if !unified_push.confirm {
        return Err(ApiError::feature_off(
            "unified_push confirmation",
            &app.name,
            "unified_push.confirm",
        ));
    }

    let body = request.read(MAX_BODY_BYTES).await?;
    let parsed: ConfirmRequest<'_> = body.parse()?;
    if parsed.code.is_empty()
        || parsed.code.len() > MAX_CODE_BYTES
        || !parsed.code.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(ApiError::invalid_request(
            "code must be a non-empty confirmation code",
        ));
    }
    let code: Box<str> = parsed.code.into();
    drop(body);

    let store = &api.node.store;
    match api
        .node
        .ask(store.confirm_device(&app.name, &client.user, &device, &code))
        .await?
    {
        ConfirmOutcome::Confirmed => Ok(StatusCode::NO_CONTENT),
        ConfirmOutcome::NotFound => Err(ApiError::not_found("this user has no such device")),
        ConfirmOutcome::Invalid => Err(ApiError::invalid_request(
            "the confirmation code is invalid or expired",
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use kitchen_telemetry::testing::Logs;
    use serde_json::json;

    use super::*;
    use crate::{
        api::{client_tokens::ClientScope, testing::TestApi},
        config::UnifiedPushConfig,
        model::{Lane, Platform},
        store::{Asked, Registration, generate_confirm_code},
        testing::{APP, web_push},
    };

    const PATH: &str = "/v1/client/devices/phone/confirm";

    fn client(user: &str, device: Option<&str>) -> Client {
        Client {
            app: APP.into(),
            user: user.into(),
            device: device.map(Into::into),
            can_register: true,
            scopes: [ClientScope::Devices].into(),
        }
    }

    fn with_unified_push(confirm: bool) -> impl Fn(&mut crate::config::Config) {
        move |config| {
            let shop = Arc::get_mut(config.apps.get_mut(APP).unwrap()).unwrap();
            shop.unified_push = Some(UnifiedPushConfig {
                confirm,
                known_servers: Default::default(),
            });
        }
    }

    fn registration(user: &str, device: &str, confirm_hash: Option<[u8; 32]>) -> Registration {
        Registration {
            app: APP.into(),
            user: user.into(),
            device: device.into(),
            platform: Platform::Android,
            address: web_push("https://ntfy.example/up1"),
            language: None,
            time_zone: None,
            app_version: None,
            version_number: None,
            attributes: None,
            encryption: None,
            replaces: None,
            confirm_hash,
        }
    }

    #[tokio::test]
    async fn returns_feature_off_when_unified_push_or_confirm_is_off() {
        let api = TestApi::for_client(client("ann", None)).await;
        let answer = api.send_json("POST", PATH, json!({ "code": "abc" })).await;
        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "feature_off");
        assert!(
            answer.message().contains("apps.shop.unified_push"),
            "{}",
            answer.message()
        );

        let api = TestApi::for_client_with(client("ann", None), with_unified_push(false)).await;
        let answer = api.send_json("POST", PATH, json!({ "code": "abc" })).await;
        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "feature_off");
        assert!(
            answer.message().contains("apps.shop.unified_push.confirm"),
            "{}",
            answer.message()
        );
    }

    #[tokio::test]
    async fn confirms_valid_code_and_never_leaks_wrong_code() {
        let (logs, _guards) = Logs::collect();
        let api = TestApi::for_client_with(client("ann", None), with_unified_push(true)).await;
        let (code, hash) = generate_confirm_code();
        api.node
            .register(registration("ann", "phone", Some(hash)))
            .await
            .unwrap();

        // Wrong code is rejected cleanly and never echoed or logged.
        let secret_guess = "wrong-secret-code-999";
        let wrong = api
            .send_json("POST", PATH, json!({ "code": secret_guess }))
            .await;
        assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(wrong.code(), "invalid_request");
        assert!(!wrong.body.to_string().contains(secret_guess));

        // Valid code returns 204 and marks the device confirmed.
        let ok = api.send_json("POST", PATH, json!({ "code": &*code })).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT);

        let app = APP.into();
        let loaded = api
            .node
            .store
            .load(
                Lane::Direct,
                &[Asked {
                    app: &app,
                    user: "ann",
                    device: Some("phone"),
                }],
                false,
            )
            .await
            .unwrap();
        assert!(loaded[0].1.is_confirmed);

        // Neither the real code nor the wrong guess appears in logs.
        let all_logs = logs.lines().join("\n");
        assert!(!all_logs.contains(&*code));
        assert!(!all_logs.contains(secret_guess));
    }

    #[tokio::test]
    async fn enforces_device_scope_and_permission_and_unknown_device() {
        let api =
            TestApi::for_client_with(client("ann", Some("other")), with_unified_push(true)).await;
        let answer = api.send_json("POST", PATH, json!({ "code": "abc" })).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);

        let api = TestApi::for_client_with(
            Client {
                can_register: false,
                ..client("ann", None)
            },
            with_unified_push(true),
        )
        .await;
        let answer = api.send_json("POST", PATH, json!({ "code": "abc" })).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);

        let api = TestApi::for_client_with(client("ann", None), with_unified_push(true)).await;
        let answer = api.send_json("POST", PATH, json!({ "code": "abc" })).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }
}
