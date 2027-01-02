//! Registration of devices, by the backend of an app and by the app itself.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::value::RawValue;

use super::{
    Api,
    admission::Caller,
    client_tokens::Client,
    device_request::{MAX_BODY_BYTES, read_registration},
    error::ApiError,
    id::Names,
    request::{UnreadRequest, check_text},
};
use crate::{
    config::Permission,
    message::{Address, Content, Extras, Message, Options, Recipient},
    model::{Lane, MessageId, Platform, ProviderKind, Urgency, new_device_id, now, timestamp},
    reason::{Explanation, StoredReason},
    store::{CONFIRM_TTL_MS, DeviceRecord, Registered, generate_confirm_code},
    story::Story,
};

const UNKNOWN_DEVICE: &str = "this user has no such device";

/// The answer to a registration, which has nothing that the caller did not send.
#[derive(Serialize)]
struct RegisteredView<'a> {
    id: &'a str,
    user: &'a str,
    platform: Platform,
    provider: ProviderKind,
    registered_at: Timestamp,
    /// Always `None`: a registration brings a removed device back.
    removed: Option<Removed<'a>>,
}

/// A device without its address, which never leaves the server.
#[derive(Serialize)]
pub struct DeviceView<'a> {
    #[serde(flatten)]
    device: RegisteredView<'a>,
    created_at: Timestamp,
    language: Option<&'a str>,
    time_zone: Option<&'a str>,
    app_version: Option<&'a str>,
    attributes: Option<&'a RawValue>,
}

#[derive(Serialize)]
struct Removed<'a> {
    at: Timestamp,
    reason: Explanation<'a>,
}

impl<'a> From<&'a DeviceRecord> for DeviceView<'a> {
    fn from(record: &'a DeviceRecord) -> Self {
        let removed = record.removed.as_ref();
        Self {
            device: RegisteredView {
                id: &record.id,
                user: &record.user,
                platform: record.platform,
                provider: record.provider,
                registered_at: timestamp(record.registered_at),
                removed: removed.map(|(at, reason)| Removed {
                    at: timestamp(*at),
                    reason: StoredReason::explain(reason),
                }),
            },
            created_at: timestamp(record.created_at),
            language: record.language.as_deref(),
            time_zone: record.time_zone.as_deref(),
            app_version: record.app_version.as_deref(),
            attributes: record.attributes.as_deref(),
        }
    }
}

/// Registers a device whose ID is made here.
pub async fn create(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    register(&api, &app, user.into(), new_device_id(), request).await
}

/// Registers a device, or replaces all that is known of it.
pub async fn put(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user, device)): Names<(String, String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    register(&api, &app, user.into(), device.into(), request).await
}

pub async fn read(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user, device)): Names<(String, String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersRead)?;
    let app = &api.app(&app)?.name;
    let store = &api.node.store;
    let record = api.node.ask(store.device(app, &user, &device)).await?;
    let record = record.ok_or_else(|| ApiError::not_found(UNKNOWN_DEVICE))?;
    Ok(Json(DeviceView::from(&record)).into_response())
}

pub async fn delete(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user, device)): Names<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    unregister(&api, &app, &user, &device).await
}

/// The same three for the app itself, whose token names the user.
pub async fn create_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    let id = new_device_id();
    check_client(&client, &id)?;
    register(&api, &client.app, client.user, id, request).await
}

pub async fn put_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names(device): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    check_client(&client, &device)?;
    register(&api, &client.app, client.user, device.into(), request).await
}

pub async fn delete_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names(device): Names<String>,
) -> Result<StatusCode, ApiError> {
    check_client(&client, &device)?;
    unregister(&api, &client.app, &client.user, &device).await
}

fn check_client(client: &Client, device: &str) -> Result<(), ApiError> {
    if !client.can_register {
        return Err(ApiError::forbidden("devices"));
    }
    let is_other = client.device.as_deref().is_some_and(|only| only != device);
    if is_other {
        return Err(ApiError::other_device());
    }
    Ok(())
}

async fn register(
    api: &Api,
    app: &str,
    user: Box<str>,
    device: Box<str>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    let app = api.app(app)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let (user_name, id) = (user.clone(), device.clone());
    let mut registration = read_registration(&body, app, &api.addresses, user, device)?;
    drop(body);
    let (platform, provider) = (registration.platform, registration.address.provider());
    let needs_confirm_feature = app
        .unified_push
        .as_ref()
        .is_some_and(|config| config.confirm)
        && matches!(registration.address, Address::WebPush { .. })
        && matches!(platform, Platform::Android | Platform::Linux);
    let confirm_code = needs_confirm_feature.then(|| {
        let (code, hash) = generate_confirm_code();
        registration.confirm_hash = Some(hash);
        code
    });
    let Registered {
        is_new,
        registered_at,
        needs_confirm,
    } = api.node.register(registration).await?;
    if needs_confirm && let Some(code) = confirm_code {
        let message = Message {
            id: MessageId::new(),
            app: app.name.clone(),
            lane: Lane::Urgent,
            urgency: Urgency::Urgent,
            category: None,
            replace_id: None,
            expires_at: now() + CONFIRM_TTL_MS,
            recipients: vec![Recipient {
                user: user_name.clone(),
                device: Some(id.clone()),
            }],
            content: Content {
                title: Some("Confirm push endpoint".into()),
                extras: Some(Box::new(Extras {
                    confirm: Some(code),
                    ..Extras::default()
                })),
                ..Content::default()
            },
            is_partial: false,
            story: Story::default(),
            traceparent: None,
            campaign: None,
            options: Some(Box::new(Options {
                is_confirmation: true,
                ..Options::default()
            })),
            done: Default::default(),
        };
        api.node.submit(vec![message], None).await?;
    }
    let view = RegisteredView {
        id: &id,
        user: &user_name,
        platform,
        provider,
        registered_at: timestamp(registered_at),
        removed: None,
    };
    let status = if is_new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)).into_response())
}

async fn unregister(
    api: &Api,
    app: &str,
    user: &str,
    device: &str,
) -> Result<StatusCode, ApiError> {
    let app = &api.app(app)?.name;
    // The path was checked, but the user can be from a token.
    check_text("the ID of the user", user)?;
    let store = &api.node.store;
    if !api.node.ask(store.unregister(app, user, device)).await? {
        return Err(ApiError::not_found(UNKNOWN_DEVICE));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, extract::Request, http::header};
    use kitchen_telemetry::testing::Logs;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::{TestApi, json_request},
        reason::Reason,
        testing::APP,
    };

    const DEVICES: &str = "/v1/apps/shop/users/ann/devices";
    const DEVICE: &str = "/v1/apps/shop/users/ann/devices/phone";
    const OWN_DEVICES: &str = "/v1/client/devices";
    const OWN_DEVICE: &str = "/v1/client/devices/phone";

    fn body() -> Value {
        json!({ "platform": "android", "address": { "fcm": { "token": "hunter2" } } })
    }

    fn client(device: Option<&str>) -> Client {
        Client {
            app: APP.into(),
            user: "ann".into(),
            device: device.map(Into::into),
            can_register: true,
            scopes: [super::super::client_tokens::ClientScope::Devices].into(),
        }
    }

    async fn devices_of_ann(api: &TestApi) -> Vec<DeviceRecord> {
        api.node.store.devices(&APP.into(), "ann").await.unwrap()
    }

    #[tokio::test]
    async fn tells_whether_a_device_is_new() {
        let api = TestApi::new().await;
        for status in [StatusCode::CREATED, StatusCode::OK] {
            let answer = api.send_json("PUT", DEVICE, body()).await;
            assert_eq!(answer.status, status);
            let [device] = &devices_of_ann(&api).await[..] else {
                panic!("one device");
            };
            let expected = json!({
                "id": "phone",
                "user": "ann",
                "platform": "android",
                "provider": "fcm",
                "registered_at": timestamp(device.registered_at),
                "removed": null,
            });
            assert_eq!(answer.body, expected);
        }
    }

    #[tokio::test]
    async fn makes_an_id_for_a_device() {
        let api = TestApi::new().await;
        let answer = api.send_json("POST", DEVICES, body()).await;
        assert_eq!(answer.status, StatusCode::CREATED);
        let id = &*devices_of_ann(&api).await[0].id;
        assert!(id.starts_with("dev_"));
        assert_eq!(answer.body["id"], id);
    }

    #[tokio::test]
    async fn shows_a_device_without_its_address_until_it_is_removed() {
        let api = TestApi::new().await;
        assert_eq!(api.call("GET", DEVICE).await.code(), "not_found");
        let mut request = body();
        request["language"] = "de".into();
        request["attributes"] = json!({ "plan": "pro" });
        let registered = api.send_json("PUT", DEVICE, request).await.body;
        let answer = api.call("GET", DEVICE).await;
        let mut expected = json!({
            "id": "phone",
            "user": "ann",
            "platform": "android",
            "provider": "fcm",
            "registered_at": registered["registered_at"],
            "removed": null,
            "created_at": registered["registered_at"],
            "language": "de",
            "time_zone": null,
            "app_version": null,
            "attributes": { "plan": "pro" },
        });
        assert_eq!((answer.status, &answer.body), (StatusCode::OK, &expected));

        let answer = api.call("DELETE", DEVICE).await;
        assert_eq!(
            (answer.status, answer.body),
            (StatusCode::NO_CONTENT, Value::Null)
        );
        let removed_at = devices_of_ann(&api).await[0].removed.as_ref().unwrap().0;
        let reason = StoredReason::from(Reason::Unregistered);
        expected["removed"] = json!({ "at": timestamp(removed_at), "reason": reason.explain() });
        assert_eq!(api.call("GET", DEVICE).await.body, expected);
        let answer = api.call("DELETE", DEVICE).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn names_can_have_any_characters_but_one() {
        let api = TestApi::new().await;
        let path = "/v1/apps/shop/users/a%2Fb%20%C3%BC/devices/x%2500";
        let answer = api.send_json("PUT", path, body()).await;
        assert_eq!(answer.body["user"], "a/b ü");
        assert_eq!(answer.body["id"], "x%00");
        for path in [
            "/v1/apps/shop/users/a%00/devices/x",
            "/v1/apps/shop/users/ann/devices/%00",
        ] {
            for method in ["GET", "DELETE", "PUT"] {
                let answer = api.send_json(method, path, body()).await;
                assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(answer.message(), "the path must not have U+0000");
            }
        }
        let long = format!("{DEVICES}/{}", "x".repeat(256));
        let answer = api.send_json("PUT", &long, body()).await;
        assert_eq!(
            answer.message(),
            "the ID of the device must have 1 to 255 bytes"
        );
        let answer = api.call("GET", "/v1/apps/shop/users/%ff").await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn needs_the_permissions_for_users() {
        let others = |without| {
            let all = Permission::ALL.iter().copied();
            TestApi::with_permissions(all.filter(move |other| *other != without))
        };
        for (method, path, permission) in [
            ("POST", DEVICES, Permission::UsersWrite),
            ("PUT", DEVICE, Permission::UsersWrite),
            ("DELETE", DEVICE, Permission::UsersWrite),
            ("GET", DEVICE, Permission::UsersRead),
        ] {
            let api = others(permission).await;
            let answer = api.send_json(method, path, body()).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN);
            assert_eq!(answer.code(), "forbidden");
            assert!(answer.message().ends_with(permission.name()));
            for app in ["bare", "unknown"] {
                let path = path.replace("shop", app);
                let answer = api.send_json(method, &path, body()).await;
                assert_eq!(answer.status, StatusCode::NOT_FOUND);
                assert_eq!(answer.code(), "unknown_app");
            }
        }
    }

    #[tokio::test]
    async fn an_app_registers_the_devices_of_its_user() {
        let api = TestApi::for_client(client(None)).await;
        let answer = api.send_json("PUT", OWN_DEVICE, body()).await;
        assert_eq!(answer.status, StatusCode::CREATED);
        assert_eq!(&*devices_of_ann(&api).await[0].id, "phone");

        let mut other = body();
        other["address"]["fcm"]["token"] = "another".into();
        let answer = api.send_json("POST", OWN_DEVICES, other).await;
        assert_eq!(answer.status, StatusCode::CREATED);
        assert!(answer.body["id"].as_str().unwrap().starts_with("dev_"));

        let answer = api.call("DELETE", OWN_DEVICE).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let devices = devices_of_ann(&api).await;
        let removed = devices.iter().filter(|device| device.removed.is_some());
        let removed: Vec<_> = removed.map(|device| &*device.id).collect();
        assert_eq!((devices.len(), &removed[..]), (2, &["phone"][..]));
    }

    #[tokio::test]
    async fn a_token_can_allow_less() {
        let api = TestApi::for_client(client(Some("phone"))).await;
        let answer = api.send_json("PUT", OWN_DEVICE, body()).await;
        assert_eq!(answer.status, StatusCode::CREATED);
        let requests = [
            ("PUT", "/v1/client/devices/tablet"),
            ("DELETE", "/v1/client/devices/tablet"),
            ("POST", OWN_DEVICES),
        ];
        for (method, path) in requests {
            let answer = api.send_json(method, path, body()).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN);
            assert!(answer.message().contains("one device"), "{}", answer.body);
        }
        assert_eq!(devices_of_ann(&api).await.len(), 1);
        let api = TestApi::for_client(Client {
            can_register: false,
            ..client(None)
        })
        .await;
        for (method, path) in requests {
            let answer = api.send_json(method, path, body()).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN);
            assert_eq!(answer.message(), "this needs the permission devices");
        }
        assert!(devices_of_ann(&api).await.is_empty());
    }

    #[tokio::test]
    async fn the_user_of_a_token_is_checked() {
        let api = TestApi::for_client(Client {
            user: "ann\0".into(),
            ..client(None)
        })
        .await;
        for method in ["PUT", "DELETE"] {
            let answer = api.send_json(method, OWN_DEVICE, body()).await;
            assert_eq!(answer.message(), "the ID of the user must not have U+0000");
        }
    }

    #[tokio::test]
    async fn an_app_has_a_rate_for_each_user() {
        let api = TestApi::for_client(client(None)).await;
        tokio::time::pause();
        // Requests that are wrong count too, and do not reach the database.
        for _ in 0..60 {
            let answer = api.send_json("PUT", OWN_DEVICE, "{}").await;
            assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let answer = api.call("DELETE", OWN_DEVICE).await;
        assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(answer.code(), "rate_limited");
        assert_eq!(answer.headers[header::RETRY_AFTER], "1");
    }

    #[tokio::test]
    async fn api_keys_are_not_for_apps_and_a_token_is_needed() {
        let api = TestApi::new().await;
        let answer = api.without_key("DELETE", OWN_DEVICE).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert!(answer.message().contains("token of the user"));
    }

    #[tokio::test]
    async fn checks_the_token_of_an_app() {
        let api = TestApi::new().await;
        // An API key is no token.
        let answer = api.send_json("PUT", OWN_DEVICE, body()).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);

        let token = sign(&json!({
            "aud": "sous-push/shop",
            "sub": "ann",
            "iat": crate::model::now() / 1000,
            "exp": crate::model::now() / 1000 + 3600,
        }));
        let mut request: Request<Body> = json_request("PUT", OWN_DEVICE, body());
        let authorization = format!("Bearer {token}").parse().unwrap();
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, authorization);
        let answer = api.send(request).await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.body);
        assert_eq!(answer.body["user"], "ann");
    }

    /// A token as the backend of the app makes it.
    fn sign(claims: &Value) -> String {
        use aws_lc_rs::hmac::{HMAC_SHA256, Key, sign};
        use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

        let encode = |text: String| BASE64_URL_SAFE_NO_PAD.encode(text);
        let header = encode(json!({ "alg": "HS256", "typ": "JWT" }).to_string());
        let signed = format!("{header}.{}", encode(claims.to_string()));
        let secret = crate::config::testing::CLIENT_SECRET;
        let signature = sign(&Key::new(HMAC_SHA256, secret.as_bytes()), signed.as_bytes());
        format!("{signed}.{}", BASE64_URL_SAFE_NO_PAD.encode(signature))
    }

    #[tokio::test]
    async fn an_outage_shows_no_address() {
        let (logs, _guards) = Logs::collect();
        let api = TestApi::new().await;
        api.node.store.close().await;
        for (method, path) in [("PUT", DEVICE), ("GET", DEVICE), ("DELETE", DEVICE)] {
            let answer = api.send_json(method, path, body()).await;
            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(answer.code(), "unavailable");
            assert!(!answer.body.to_string().contains("hunter2"));
        }
        let lines = logs.lines();
        assert!(
            !lines.iter().any(|line| line.contains("hunter2")),
            "{lines:?}"
        );
    }
}
