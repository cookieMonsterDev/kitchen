//! Batches of events that wait for a webhook or have failed.

use std::{collections::BTreeSet, sync::Arc};

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    Api,
    admission::Caller,
    error::ApiError,
    id::{Names, parse},
    lists::{cursor, page_after_id},
};
use crate::{
    config::Permission,
    model::{EventBatchId, EventBatchStatus, timestamp},
    store::{EventBatchFilter, EventBatchRecord, EventBatchState},
};

/// The name of the list, for its cursors.
const EVENT_BATCHES: &str = "event-batches";

const UNKNOWN_BATCH: &str = "this API key has no such batch of events, or it was delivered";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    status: Option<String>,
    limit: Option<String>,
    cursor: Option<String>,
}

#[derive(Serialize)]
struct EventBatchView<'a> {
    id: EventBatchId,
    webhook: &'a str,
    status: EventBatchStatus,
    created_at: Timestamp,
    /// The next try. `None` while one runs, and after the last one.
    due_at: Option<Timestamp>,
    tries: u32,
    /// The number of events.
    events: u32,
    last_error: Option<&'a str>,
}

impl<'a> From<&'a EventBatchRecord> for EventBatchView<'a> {
    fn from(batch: &'a EventBatchRecord) -> Self {
        let (status, due_at) = match batch.state {
            EventBatchState::Waiting(due_at) => {
                (EventBatchStatus::Waiting, Some(timestamp(due_at)))
            }
            EventBatchState::Sending => (EventBatchStatus::Sending, None),
            EventBatchState::Failed => (EventBatchStatus::Failed, None),
        };
        Self {
            id: batch.id,
            webhook: &batch.webhook,
            status,
            created_at: timestamp(batch.id.created_at()),
            due_at,
            tries: batch.tries,
            events: batch.count,
            last_error: batch.last_error.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct EventBatchList<'a> {
    event_batches: Vec<EventBatchView<'a>>,
    next_cursor: Option<String>,
}

/// Those of the webhooks that belong to the apps of the API key.
pub async fn list(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    caller.require_permission(Permission::EventsRead)?;
    let Query(query) = query?;
    let status = query.status.map(|name| {
        name.parse().map_err(|_| {
            let known = EventBatchStatus::ALL.iter().map(|known| known.name());
            ApiError::must_be_one_of("status", known)
        })
    });
    let filter = EventBatchFilter {
        webhooks: webhooks(&api, &caller),
        status: status.transpose()?,
    };
    let page = page_after_id(
        EVENT_BATCHES,
        query.limit.as_deref(),
        query.cursor.as_deref(),
    )?;
    let store = &api.node.store;
    let page = api.node.ask(store.event_batches(&filter, page)).await?;
    let list = EventBatchList {
        event_batches: page.batches.iter().map(EventBatchView::from).collect(),
        next_cursor: page.next.map(|id| cursor(EVENT_BATCHES, &id)),
    };
    Ok(Json(list).into_response())
}

pub async fn redeliver(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(id): Names<String>,
) -> Result<Response, ApiError> {
    caller.require_permission(Permission::EventsWrite)?;
    let id = parse(&id, UNKNOWN_BATCH)?;
    let (store, webhooks) = (&api.node.store, webhooks(&api, &caller));
    let batch = api.node.ask(store.redeliver(&webhooks, id)).await?;
    let batch = batch.ok_or_else(|| ApiError::not_found(UNKNOWN_BATCH))?;
    let view = Json(EventBatchView::from(&batch));
    Ok((StatusCode::ACCEPTED, view).into_response())
}

/// The webhooks that only apps of the API key use. A batch can have events of every app that uses its
/// webhook, so a key that has only some of these apps would reach the others.
fn webhooks(api: &Api, caller: &Caller) -> BTreeSet<Arc<str>> {
    let webhooks_of = |are_own: bool| -> BTreeSet<Arc<str>> {
        let apps = api.apps.iter();
        let apps = apps.filter(|(name, _)| caller.api_key().apps.contains(*name) == are_own);
        apps.filter_map(|(_, app)| app.webhook.clone()).collect()
    };
    &webhooks_of(true) - &webhooks_of(false)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::{TestAnswer, TestApi},
        config::App,
        model::{Lane, Millis, Status, now},
        store::{Finished, Results},
        testing::{ended, message, user},
        webhooks::{EventQueue, EventsEnd, EventsEnded},
    };

    const PATH: &str = "/v1/event-batches";
    const CREATED_AT: Millis = 1_798_538_400_012;

    #[test]
    fn shows_the_state_of_a_batch() {
        let id = EventBatchId::first_at(CREATED_AT);
        for (state, status, due_at) in [
            (
                EventBatchState::Waiting(CREATED_AT + 988),
                "waiting",
                Some("2026-12-29T10:00:01Z"),
            ),
            (EventBatchState::Sending, "sending", None),
            (EventBatchState::Failed, "failed", None),
        ] {
            let batch = EventBatchRecord {
                id,
                webhook: "main".into(),
                lane: Lane::Direct,
                state,
                tries: 2,
                count: 7,
                last_error: Some("status 500".into()),
            };
            let expected = json!({
                "id": id,
                "webhook": "main",
                "status": status,
                "created_at": "2026-12-29T10:00:00.012Z",
                "due_at": due_at,
                "tries": 2,
                "events": 7,
                "last_error": "status 500",
            });
            assert_eq!(json!(EventBatchView::from(&batch)), expected);
        }
    }

    /// Ends a message of the app `shop`, so that an event waits for the webhook `main`.
    async fn end_message(api: &TestApi) {
        let finished = Finished {
            message: api.accept(message([user("ann")]), true).await,
            finished_at: now(),
            deliveries: vec![ended("ann", "phone", Status::Failed, None)],
        };
        let results = Results {
            finished: vec![finished],
            ..Results::default()
        };
        api.node.store.record_now(results).await.unwrap();
    }

    fn batches(answer: &TestAnswer) -> &[Value] {
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.body["event_batches"].as_array().unwrap()
    }

    #[tokio::test]
    async fn lists_batches_and_sends_them_again() {
        let api = TestApi::new().await;
        end_message(&api).await;
        let store = &api.node.store;
        let taken = store.take_events("main", 9).await.unwrap();
        let failed = taken[0].id;
        let end = EventsEnd::Failed {
            error: "status 500".into(),
        };
        let end = EventsEnded { id: failed, end };
        store.end_events(vec![end]).await.unwrap();
        end_message(&api).await;

        let answer = api.call("GET", &format!("{PATH}?limit=1")).await;
        let [waiting] = batches(&answer) else {
            panic!("{}", answer.body);
        };
        assert_eq!(
            (&waiting["status"], &waiting["events"]),
            (&json!("waiting"), &json!(1))
        );
        let next = answer.body["next_cursor"].as_str().unwrap();
        let after = api.call("GET", &format!("{PATH}?cursor={next}")).await;
        assert_eq!(after.body["next_cursor"], Value::Null);
        let by_status = api.call("GET", &format!("{PATH}?status=failed")).await;
        assert_eq!(batches(&by_status), batches(&after));
        let [batch] = batches(&after) else {
            panic!("{}", after.body);
        };
        assert_eq!(batch["id"], json!(failed));
        assert_eq!(batch["last_error"], "status 500");
        let sending = api.call("GET", &format!("{PATH}?status=sending")).await;
        assert!(batches(&sending).is_empty());

        let path = format!("{PATH}/{failed}/redeliver");
        let answer = api.call("POST", &path).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        assert_eq!(answer.body["id"], json!(failed));
        assert_eq!(answer.body["status"], "waiting");
        let unknown = EventBatchId::new();
        for id in [&*unknown.to_string(), "7"] {
            let answer = api.call("POST", &format!("{PATH}/{id}/redeliver")).await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND);
            assert_eq!(answer.code(), "not_found");
        }
        api.node.store.close().await;
        assert_eq!(api.call("POST", &path).await.code(), "unavailable");
        assert_eq!(api.call("GET", PATH).await.code(), "unavailable");
    }

    /// Such a batch can have events of the other app, which may not even be known to the key.
    #[tokio::test]
    async fn a_batch_belongs_to_keys_with_all_apps_of_its_webhook() {
        let other = |webhook: Option<&str>| App {
            webhook: webhook.map(Into::into),
            ..App::bare("bare")
        };
        for (other, apps, is_own) in [
            (other(None), &["shop"][..], true),
            (other(None), &["bare"], false),
            (other(Some("main")), &["shop"], false),
            (other(Some("main")), &["shop", "bare"], true),
        ] {
            let api = TestApi::with(|config| {
                config.apps.insert("bare".into(), other.into());
                config.api_keys[0].apps = apps.iter().map(|app| (*app).into()).collect();
            })
            .await;
            end_message(&api).await;
            let taken = api.node.store.take_events("main", 9).await.unwrap();
            let answer = api.call("GET", PATH).await;
            assert_eq!(batches(&answer).len(), usize::from(is_own), "{apps:?}");
            let path = format!("{PATH}/{}/redeliver", taken[0].id);
            let answer = api.call("POST", &path).await;
            assert_eq!(answer.status == StatusCode::ACCEPTED, is_own, "{apps:?}");
        }
    }

    #[tokio::test]
    async fn refuses_a_query_that_it_does_not_know() {
        let api = TestApi::new().await;
        let messages = cursor("messages", &EventBatchId::first_at(CREATED_AT));
        for (query, code) in [
            ("status=delivered", "invalid_request"),
            ("limit=101", "invalid_request"),
            ("webhook=main", "invalid_request"),
            (&format!("cursor={messages}"), "invalid_cursor"),
        ] {
            let answer = api.call("GET", &format!("{PATH}?{query}")).await;
            assert_eq!(answer.code(), code, "{query}");
        }
    }

    #[tokio::test]
    async fn reading_and_sending_again_have_permissions_of_their_own() {
        let id = EventBatchId::first_at(CREATED_AT);
        let redeliver = format!("{PATH}/{id}/redeliver");
        let api = TestApi::with_permissions([Permission::EventsRead]).await;
        assert_eq!(api.call("GET", PATH).await.status, StatusCode::OK);
        let answer = api.call("POST", &redeliver).await;
        assert_eq!(answer.message(), "this needs the permission events:write");
        let api = TestApi::with_permissions([Permission::EventsWrite]).await;
        let answer = api.call("GET", PATH).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        assert_eq!(answer.message(), "this needs the permission events:read");
    }
}
