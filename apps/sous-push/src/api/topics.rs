//! Topic subscription endpoints (Phase 2A).

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};

use super::{
    Api, CLIENT_TOPICS,
    admission::Caller,
    client_tokens::{Client, ClientScope},
    error::ApiError,
    id::Names,
    message_request::MAX_ID_BYTES,
    request::{List, Text, UnreadRequest, check_name},
};
use crate::config::Permission;

/// Maximum topic name length in bytes.
pub const MAX_TOPIC_BYTES: usize = 64;

/// Maximum total entries (`add` + `remove`) in one batch subscription request.
const MAX_BATCH_ENTRIES: usize = 1_000;

/// Enough room for 1,000 entries with 255-byte user and device IDs.
const MAX_BODY_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscriptionBatch<'a> {
    #[serde(borrow, default)]
    add: Option<List<SubscriptionEntry<'a>, MAX_BATCH_ENTRIES>>,
    #[serde(borrow, default)]
    remove: Option<List<SubscriptionEntry<'a>, MAX_BATCH_ENTRIES>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscriptionEntry<'a> {
    #[serde(borrow)]
    user: Text<'a>,
    #[serde(borrow)]
    device: Option<Text<'a>>,
}

#[derive(Serialize)]
struct ChangedView {
    added: u64,
    removed: u64,
}

#[derive(Serialize)]
struct UserTopicsView<'a> {
    topics: Vec<UserTopicEntry<'a>>,
}

#[derive(Serialize)]
struct UserTopicEntry<'a> {
    topic: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<&'a str>,
}

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/topics/{topic}/subscriptions", post(change_batch))
        .route("/users/{user}/topics", get(list_user_topics))
        .route(
            "/users/{user}/topics/{topic}",
            put(subscribe_user).delete(unsubscribe_user),
        )
}

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new().route(CLIENT_TOPICS, put(subscribe_own).delete(unsubscribe_own))
}

async fn change_batch(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, topic)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    let app = &api.app(&app)?.name;
    check_name("topic", &topic, MAX_TOPIC_BYTES)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let batch: SubscriptionBatch = body.parse()?;
    let add = parse_entries(batch.add)?;
    let remove = parse_entries(batch.remove)?;
    if add.len() + remove.len() > MAX_BATCH_ENTRIES {
        return Err(ApiError::invalid_request(format!(
            "add and remove together can have at most {MAX_BATCH_ENTRIES} entries"
        )));
    }
    drop(body);
    let counts = api
        .node
        .ask(
            api.node
                .store
                .change_subscriptions(app, &topic, &add, &remove),
        )
        .await?;
    Ok(Json(ChangedView {
        added: counts.added,
        removed: counts.removed,
    })
    .into_response())
}

type SubscriptionKey = (Box<str>, Box<str>);

fn parse_entries(
    entries: Option<List<SubscriptionEntry<'_>, MAX_BATCH_ENTRIES>>,
) -> Result<Vec<SubscriptionKey>, ApiError> {
    let Some(entries) = entries else {
        return Ok(Vec::new());
    };
    if entries.is_too_long() {
        return Err(ApiError::invalid_request(format!(
            "add and remove together can have at most {MAX_BATCH_ENTRIES} entries"
        )));
    }
    let mut parsed = Vec::with_capacity(entries.0.len());
    for entry in entries.0 {
        check_name("the ID of a user", &entry.user, MAX_ID_BYTES)?;
        let device: Box<str> = match entry.device {
            Some(device) => {
                check_name("the ID of a device", &device, MAX_ID_BYTES)?;
                device.into()
            }
            None => Box::from(""),
        };
        parsed.push((entry.user.into(), device));
    }
    Ok(parsed)
}

async fn list_user_topics(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersRead)?;
    let app = &api.app(&app)?.name;
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    let records = api.node.ask(api.node.store.user_topics(app, &user)).await?;
    let view = UserTopicsView {
        topics: records
            .iter()
            .map(|record| UserTopicEntry {
                topic: &record.topic,
                device: record.device.as_deref(),
            })
            .collect(),
    };
    Ok(Json(view).into_response())
}

async fn subscribe_user(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user, topic)): Names<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    let app = &api.app(&app)?.name;
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    check_name("topic", &topic, MAX_TOPIC_BYTES)?;
    api.node
        .ask(api.node.store.subscribe(app, &topic, &user, None))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unsubscribe_user(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user, topic)): Names<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    let app = &api.app(&app)?.name;
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    check_name("topic", &topic, MAX_TOPIC_BYTES)?;
    api.node
        .ask(api.node.store.unsubscribe_user(app, &topic, &user))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn subscribe_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names(topic): Names<String>,
) -> Result<StatusCode, ApiError> {
    check_client_topics(&client, &topic)?;
    api.node
        .ask(
            api.node
                .store
                .subscribe(&client.app, &topic, &client.user, client.device.as_deref()),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unsubscribe_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names(topic): Names<String>,
) -> Result<StatusCode, ApiError> {
    check_client_topics(&client, &topic)?;
    api.node
        .ask(api.node.store.unsubscribe_device(
            &client.app,
            &topic,
            &client.user,
            client.device.as_deref(),
        ))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn check_client_topics(client: &Client, topic: &str) -> Result<(), ApiError> {
    if !client.can(ClientScope::Topics) {
        return Err(ApiError::forbidden(ClientScope::Topics.name()));
    }
    check_name("the ID of the user", &client.user, MAX_ID_BYTES)?;
    if let Some(device) = &client.device {
        check_name("the ID of the device", device, MAX_ID_BYTES)?;
    }
    check_name("topic", topic, MAX_TOPIC_BYTES)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{api::testing::TestApi, testing::APP};

    fn client(user: &str, device: Option<&str>, scopes: &[ClientScope]) -> Client {
        Client {
            app: APP.into(),
            user: user.into(),
            device: device.map(Into::into),
            can_register: scopes.contains(&ClientScope::Devices),
            scopes: scopes.iter().copied().collect(),
        }
    }

    #[tokio::test]
    async fn manages_subscriptions_via_backend_endpoints() {
        let api = TestApi::new().await;
        let answer = api
            .send_json(
                "POST",
                "/v1/apps/shop/topics/news/subscriptions",
                json!({
                    "add": [
                        { "user": "ann" },
                        { "user": "ann", "device": "phone" },
                        { "user": "bob" },
                    ],
                }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body, json!({ "added": 3, "removed": 0 }));

        let put = api
            .call("PUT", "/v1/apps/shop/users/ann/topics/alerts")
            .await;
        assert_eq!(put.status, StatusCode::NO_CONTENT);

        let listed = api.call("GET", "/v1/apps/shop/users/ann/topics").await;
        assert_eq!(listed.status, StatusCode::OK);
        assert_eq!(
            listed.body,
            json!({
                "topics": [
                    { "topic": "alerts" },
                    { "topic": "news" },
                    { "topic": "news", "device": "phone" },
                ]
            })
        );

        let deleted = api
            .call("DELETE", "/v1/apps/shop/users/ann/topics/news")
            .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        let listed = api.call("GET", "/v1/apps/shop/users/ann/topics").await;
        assert_eq!(listed.body, json!({ "topics": [{ "topic": "alerts" }] }));
    }

    #[tokio::test]
    async fn enforces_batch_limit_and_permissions() {
        let api = TestApi::new().await;
        let too_many: Vec<_> = (0..1001)
            .map(|i| json!({ "user": format!("u{i}") }))
            .collect();
        let answer = api
            .send_json(
                "POST",
                "/v1/apps/shop/topics/news/subscriptions",
                json!({ "add": too_many }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);

        let half: Vec<_> = (0..501)
            .map(|i| json!({ "user": format!("u{i}") }))
            .collect();
        let answer = api
            .send_json(
                "POST",
                "/v1/apps/shop/topics/news/subscriptions",
                json!({ "add": half, "remove": half }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);

        let read_only = TestApi::with_permissions([Permission::UsersRead]).await;
        assert_eq!(
            read_only
                .call("PUT", "/v1/apps/shop/users/ann/topics/news")
                .await
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            read_only
                .call("GET", "/v1/apps/shop/users/ann/topics")
                .await
                .status,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn client_token_subscribes_only_itself_and_requires_topics_scope() {
        // Without topics scope -> 403.
        let no_scope = TestApi::for_client(client("ann", None, &[ClientScope::Devices])).await;
        let answer = no_scope.call("PUT", "/v1/client/topics/news").await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        assert_eq!(answer.message(), "this needs the permission topics");

        // Device-bound client token subscribes only that device of its own user.
        let bound = TestApi::for_client(client("ann", Some("phone"), &[ClientScope::Topics])).await;
        assert_eq!(
            bound.call("PUT", "/v1/client/topics/news").await.status,
            StatusCode::NO_CONTENT
        );
        let ann_topics = bound
            .node
            .store
            .user_topics(&APP.into(), "ann")
            .await
            .unwrap();
        assert_eq!(ann_topics.len(), 1);
        assert_eq!(ann_topics[0].device.as_deref(), Some("phone"));

        assert_eq!(
            bound.call("DELETE", "/v1/client/topics/news").await.status,
            StatusCode::NO_CONTENT
        );
        assert!(
            bound
                .node
                .store
                .user_topics(&APP.into(), "ann")
                .await
                .unwrap()
                .is_empty()
        );

        // User-wide client token subscribes the whole user.
        let whole = TestApi::for_client(client("ann", None, &[ClientScope::Topics])).await;
        assert_eq!(
            whole.call("PUT", "/v1/client/topics/news").await.status,
            StatusCode::NO_CONTENT
        );
        let ann_topics = whole
            .node
            .store
            .user_topics(&APP.into(), "ann")
            .await
            .unwrap();
        assert_eq!(ann_topics.len(), 1);
        assert_eq!(ann_topics[0].device, None);
    }
}
