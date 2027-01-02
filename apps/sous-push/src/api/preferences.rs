//! User category preferences endpoints (Phase 3D).
//!
//! Preferences are always available (not an optional feature). Users can opt in or out of
//! categories unless a category is configured as `required = true`.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::State,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;

use super::{
    Api, CLIENT_PREFERENCES,
    admission::Caller,
    client_tokens::{Client, ClientScope},
    error::ApiError,
    id::Names,
    message_request::{MAX_CATEGORY_BYTES, MAX_ID_BYTES},
    request::{Entries, UnreadRequest, check_name},
};
use crate::{
    config::{App, Permission},
    model::{Millis, now},
};

/// Maximum categories accepted in one `PATCH` request.
const MAX_PREFERENCES: usize = 100;

/// Plenty for 100 category names and booleans.
const MAX_BODY_BYTES: usize = 32 * 1024;

#[derive(Serialize)]
struct PreferencesView<'a> {
    categories: BTreeMap<&'a str, CategoryPreferenceView<'a>>,
}

#[derive(Serialize)]
struct CategoryPreferenceView<'a> {
    name: &'a str,
    is_on: bool,
    is_required: bool,
}

pub fn routes() -> Router<Arc<Api>> {
    Router::new().route(
        "/users/{user}/preferences",
        get(read_user).patch(patch_user),
    )
}

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new().route(CLIENT_PREFERENCES, get(read_own).patch(patch_own))
}

async fn read_user(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersRead)?;
    let app = api.app(&app)?;
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    read_preferences(&api, app, &user).await
}

async fn patch_user(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    let app = api.app(&app)?;
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    patch_preferences(&api, app, &user, request).await
}

async fn read_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
) -> Result<Response, ApiError> {
    check_client_preferences(&client)?;
    let app = api.app(&client.app)?;
    read_preferences(&api, app, &client.user).await
}

async fn patch_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    check_client_preferences(&client)?;
    let app = api.app(&client.app)?;
    patch_preferences(&api, app, &client.user, request).await
}

fn check_client_preferences(client: &Client) -> Result<(), ApiError> {
    if !client.can(ClientScope::Preferences) {
        return Err(ApiError::forbidden(ClientScope::Preferences.name()));
    }
    check_name("the ID of the user", &client.user, MAX_ID_BYTES)
}

async fn read_preferences(api: &Api, app: &App, user: &str) -> Result<Response, ApiError> {
    let stored = api
        .node
        .ask(api.node.store.user(&app.name, user))
        .await?
        .map(|row| row.preferences)
        .unwrap_or_default();
    Ok(Json(build_view(app, &stored)).into_response())
}

async fn patch_preferences(
    api: &Api,
    app: &App,
    user: &str,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    let body = request.read(MAX_BODY_BYTES).await?;
    let Entries(entries) = body
        .parse::<Entries<'_, bool, MAX_PREFERENCES>>()
        .map_err(|error| {
            if error.code() == "malformed_json" {
                error
            } else {
                ApiError::invalid_request(
                    "preferences must be an object mapping category names to booleans",
                )
            }
        })?;
    if entries.len() > MAX_PREFERENCES {
        return Err(ApiError::invalid_request(format!(
            "preferences can change at most {MAX_PREFERENCES} categories at once"
        )));
    }
    let mut updates = BTreeMap::new();
    for (category, is_on) in entries {
        check_name("category", &category, MAX_CATEGORY_BYTES)?;
        if !app.categories.is_empty() && !app.categories.contains_key(&*category) {
            return Err(ApiError::unknown_category(format!(
                "category is not in `apps.{}.categories`",
                app.name
            )));
        }
        if !is_on
            && app
                .categories
                .get(&*category)
                .is_some_and(|config| config.is_required)
        {
            return Err(ApiError::invalid_request(
                "required categories cannot be turned off",
            ));
        }
        if updates
            .insert(Box::<str>::from(&*category), is_on)
            .is_some()
        {
            return Err(ApiError::invalid_request(
                "preferences has the same category twice",
            ));
        }
    }
    drop(body);

    let stored = api
        .node
        .ask(
            api.node
                .store
                .update_preferences(&app.name, user, &updates, now()),
        )
        .await?;
    Ok(Json(build_view(app, &stored)).into_response())
}

fn build_view<'a>(
    app: &'a App,
    stored: &'a BTreeMap<Box<str>, (bool, Millis)>,
) -> PreferencesView<'a> {
    let mut categories = BTreeMap::new();
    if app.categories.is_empty() {
        for (key, &(is_on, _)) in stored {
            categories.insert(
                &**key,
                CategoryPreferenceView {
                    name: key,
                    is_on,
                    is_required: false,
                },
            );
        }
    } else {
        for (key, config) in &app.categories {
            let is_on = if config.is_required {
                true
            } else {
                stored
                    .get(key)
                    .map_or(config.default_on, |&(stored_on, _)| stored_on)
            };
            categories.insert(
                &**key,
                CategoryPreferenceView {
                    name: config.name.as_deref().unwrap_or(key),
                    is_on,
                    is_required: config.is_required,
                },
            );
        }
    }
    PreferencesView { categories }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;
    use crate::{api::testing::TestApi, config::CategoryConfig, testing::APP};

    const PATH: &str = "/v1/apps/shop/users/ann/preferences";

    fn with_categories(config: &mut crate::config::Config) {
        let app = Arc::get_mut(config.apps.get_mut(APP).unwrap()).unwrap();
        app.categories = BTreeMap::from([
            (
                "orders".into(),
                CategoryConfig {
                    name: Some("Orders".into()),
                    is_required: false,
                    default_on: true,
                },
            ),
            (
                "news".into(),
                CategoryConfig {
                    name: None,
                    is_required: false,
                    default_on: false,
                },
            ),
            (
                "security".into(),
                CategoryConfig {
                    name: Some("Security".into()),
                    is_required: true,
                    default_on: true,
                },
            ),
        ]);
    }

    fn client(user: &str, scopes: &[ClientScope]) -> Client {
        Client {
            app: APP.into(),
            user: user.into(),
            device: None,
            can_register: scopes.contains(&ClientScope::Devices),
            scopes: scopes.iter().copied().collect(),
        }
    }

    #[tokio::test]
    async fn reads_updates_and_enforces_required_and_unknown_categories() {
        let api = TestApi::with(with_categories).await;

        let initial = api.call("GET", PATH).await;
        assert_eq!(initial.status, StatusCode::OK);
        assert_eq!(
            initial.body,
            json!({
                "categories": {
                    "news": { "name": "news", "is_on": false, "is_required": false },
                    "orders": { "name": "Orders", "is_on": true, "is_required": false },
                    "security": { "name": "Security", "is_on": true, "is_required": true },
                }
            })
        );

        let patched = api
            .send_json("PATCH", PATH, json!({ "news": true, "orders": false }))
            .await;
        assert_eq!(patched.status, StatusCode::OK);
        assert_eq!(patched.body["categories"]["news"]["is_on"], true);
        assert_eq!(patched.body["categories"]["orders"]["is_on"], false);
        assert_eq!(patched.body["categories"]["security"]["is_on"], true);

        // Turning off a required category is rejected with 422.
        let required_off = api
            .send_json("PATCH", PATH, json!({ "security": false }))
            .await;
        assert_eq!(required_off.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(required_off.code(), "invalid_request");

        // Keeping a required category on is accepted.
        let required_on = api
            .send_json("PATCH", PATH, json!({ "security": true }))
            .await;
        assert_eq!(required_on.status, StatusCode::OK);

        // Unknown category is rejected with 422 unknown_category.
        let unknown = api
            .send_json("PATCH", PATH, json!({ "unknown": false }))
            .await;
        assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(unknown.code(), "unknown_category");

        // Non-boolean value is rejected with 422.
        let wrong_type = api.send_json("PATCH", PATH, json!({ "news": "yes" })).await;
        assert_eq!(wrong_type.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(wrong_type.code(), "invalid_request");

        // Stored timestamp is preserved in `users.preferences`.
        let row = api
            .node
            .store
            .user(&APP.into(), "ann")
            .await
            .unwrap()
            .unwrap();
        assert!(row.preferences["news"].0);
        assert!(row.preferences["news"].1 > 0);
        assert!(!row.preferences["orders"].0);
    }

    #[tokio::test]
    async fn enforces_api_key_permissions_and_client_token_scope() {
        let read_only = TestApi::with_permissions([Permission::UsersRead]).await;
        assert_eq!(read_only.call("GET", PATH).await.status, StatusCode::OK);
        assert_eq!(
            read_only
                .send_json("PATCH", PATH, json!({ "news": false }))
                .await
                .status,
            StatusCode::FORBIDDEN
        );

        let write_only = TestApi::with_permissions([Permission::UsersWrite]).await;
        assert_eq!(
            write_only.call("GET", PATH).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            write_only
                .send_json("PATCH", PATH, json!({ "news": false }))
                .await
                .status,
            StatusCode::OK
        );

        // Client without `preferences` scope is forbidden.
        let no_scope = TestApi::for_client(client("ann", &[ClientScope::Devices])).await;
        assert_eq!(
            no_scope.call("GET", CLIENT_PREFERENCES).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            no_scope
                .send_json("PATCH", CLIENT_PREFERENCES, json!({ "news": false }))
                .await
                .status,
            StatusCode::FORBIDDEN
        );

        // Client with `preferences` scope reads and updates only their own user.
        let allowed = TestApi::for_client(client("ann", &[ClientScope::Preferences])).await;
        let updated = allowed
            .send_json("PATCH", CLIENT_PREFERENCES, json!({ "news": false }))
            .await;
        assert_eq!(updated.status, StatusCode::OK);
        assert_eq!(updated.body["categories"]["news"]["is_on"], false);
        let fetched = allowed.call("GET", CLIENT_PREFERENCES).await;
        assert_eq!(fetched.status, StatusCode::OK);
        assert_eq!(fetched.body["categories"]["news"]["is_on"], false);
    }
}
