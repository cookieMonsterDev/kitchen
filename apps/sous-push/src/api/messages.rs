//! Messages: sending, reading and cancelling.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use jiff::Timestamp;
use kitchen_telemetry::current_traceparent;
use serde::{Deserialize, Serialize, Serializer};

use super::{
    Api,
    admission::{Caller, Counted},
    error::ApiError,
    id::{Names, parse},
    lists::{MAX_LIMIT, cursor, page, page_after_id},
    message_request::{
        MAX_BODY_BYTES, MAX_CATEGORY_BYTES, MAX_ID_BYTES, SendContext, batch_template_names,
        message_template_names, read_batch, read_message,
    },
    request::{ReadBody, UnreadRequest, check_name},
};
use crate::{
    config::{Feature, Permission},
    message::{Counts, Message},
    model::{AppName, MessageId, Millis, ProviderKind, Status, Urgency, timestamp},
    reason::{Explanation, StoredReason},
    store::{
        Accepted, Cancelled, DeliveryCursor, DeliveryRecord, IdempotencyKey, MessageFilter,
        MessageSummary, Page, StoreError,
    },
    story::{DeliveryEnd, EntryView, Story},
};

pub const IDEMPOTENCY_KEY: &str = "idempotency-key";
const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;

/// The names of the lists, for their cursors.
const MESSAGES: &str = "messages";
const DELIVERIES: &str = "deliveries";

pub const UNKNOWN_MESSAGE: &str = "there is no such message, or its records were deleted";

/// The query of `GET /messages`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    status: Option<String>,
    category: Option<String>,
    user: Option<String>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<String>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageQuery {
    limit: Option<String>,
    cursor: Option<String>,
}

#[derive(Serialize)]
struct Sent {
    id: MessageId,
}

#[derive(Serialize)]
struct SentBatch {
    messages: Vec<Sent>,
}

/// Answers after the commit: 202 for a new message, and 200 for a repeated request.
pub async fn send(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    let (status, id, _) = accept(
        &api,
        &caller,
        &app,
        request,
        "/messages",
        message_template_names,
        read_message,
    )
    .await?;
    Ok((status, Json(Sent { id })).into_response())
}

/// Accepts all messages of a request, or none.
pub async fn send_batch(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    let path = "/messages/batch";
    let (status, first, count) = accept(
        &api,
        &caller,
        &app,
        request,
        path,
        batch_template_names,
        read_batch,
    )
    .await?;
    let messages = (0..count).map(|position| Sent {
        id: first.nth(position),
    });
    let batch = SentBatch {
        messages: messages.collect(),
    };
    Ok((status, Json(batch)).into_response())
}

/// Returns the first ID and the number of messages, whose IDs follow each other.
async fn accept(
    api: &Api,
    caller: &Caller,
    app: &str,
    request: UnreadRequest,
    path: &str,
    find_templates: impl FnOnce(&ReadBody, &crate::config::App) -> Result<Vec<Box<str>>, ApiError>,
    read: impl FnOnce(&ReadBody, &SendContext<'_>) -> Result<Vec<Message>, ApiError>,
) -> Result<(StatusCode, MessageId, u32), ApiError> {
    caller.require(app, Permission::MessagesSend)?;
    let app = api.app(app)?;
    let key = idempotency_key(&request.headers)?;
    let trace = sampled_trace(&request.headers);
    let body = request.read(MAX_BODY_BYTES).await?;
    let names = find_templates(&body, app)?;
    let loaded = if names.is_empty() {
        HashMap::new()
    } else {
        let refs: Vec<&str> = names.iter().map(Box::as_ref).collect();
        api.node
            .ask(api.node.store.templates_by_name(&app.name, &refs))
            .await?
    };
    let context = SendContext {
        app,
        providers: &api.node.providers,
        templates: &loaded,
        trace,
    };
    let messages = read(&body, &context)?;
    let key = key.map(|key| IdempotencyKey::new(&app.name, &key, path, &body));
    drop(body);
    let (first, count) = (messages[0].id, messages.len() as u32);
    let accepted = match api.admission.count(caller, &messages) {
        Ok(counted) => submit(api, caller, messages, key, counted).await?,
        // The caller may not have got the answer to a request that was stored.
        Err(refused) => find_repeated(api, key.as_ref()).await.ok_or(refused)?,
    };
    match accepted {
        Accepted::Stored => Ok((StatusCode::ACCEPTED, first, count)),
        Accepted::Repeated { first, count } => Ok((StatusCode::OK, first, count)),
        Accepted::Conflict => Err(ApiError::idempotency_conflict()),
    }
}

/// Messages that are not stored do not count. They stay counted when nobody knows, such as after the
/// client went away.
pub(super) async fn submit(
    api: &Api,
    caller: &Caller,
    messages: Vec<Message>,
    key: Option<IdempotencyKey>,
    counted: Counted,
) -> Result<Accepted, StoreError> {
    let accepted = api.node.submit(messages, key).await;
    let may_be_stored = matches!(
        accepted,
        Ok(Accepted::Stored) | Err(StoreError::Unconfirmed(_))
    );
    if !may_be_stored {
        api.admission.give_back(caller, counted);
    }
    accepted
}

/// `None` also when the database fails.
pub(super) async fn find_repeated(api: &Api, key: Option<&IdempotencyKey>) -> Option<Accepted> {
    api.node.ask(api.node.store.repeated(key?)).await.ok()?
}

pub fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(key) = headers.get(IDEMPOTENCY_KEY) else {
        return Ok(None);
    };
    let key = key.to_str().unwrap_or_default();
    let is_key = (1..=MAX_IDEMPOTENCY_KEY_BYTES).contains(&key.len())
        && key.bytes().all(|byte| byte.is_ascii_graphic());
    is_key.then(|| Some(key.to_owned())).ok_or_else(|| {
        ApiError::invalid_request(format!(
            "Idempotency-Key must have 1 to {MAX_IDEMPOTENCY_KEY_BYTES} visible ASCII characters"
        ))
    })
}

/// The `traceparent` of this request, or that of the caller when this server exports no traces. `None`
/// when the trace is not recorded, because then nobody can look it up.
pub(super) fn sampled_trace(headers: &HeaderMap) -> Option<String> {
    let trace = current_traceparent().or_else(|| {
        let trace = headers.get("traceparent")?.to_str().ok()?;
        Some(trace.to_owned())
    })?;
    is_sampled(&trace).then_some(trace)
}

/// Whether this is a `traceparent` of version 00 with the flag `sampled`.
fn is_sampled(trace: &str) -> bool {
    let is_hex = |digit: u8| matches!(digit, b'0'..=b'9' | b'a'..=b'f');
    let mut parts = trace.split('-');
    let mut next = |length: usize| {
        let part = parts.next()?;
        (part.len() == length && part.bytes().all(is_hex)).then_some(part)
    };
    let (version, ids, flags) = (next(2), (next(32), next(16)), next(2));
    let flags = flags.and_then(|flags| u8::from_str_radix(flags, 16).ok());
    version == Some("00")
        && ids.0.is_some()
        && ids.1.is_some()
        && flags.is_some_and(|flags| flags & 1 == 1)
        && parts.next().is_none()
}

/// A message without its deliveries.
#[derive(Serialize)]
struct MessageView<'a> {
    id: MessageId,
    app: &'a AppName,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Explanation<'a>>,
    urgency: Urgency,
    category: Option<&'a str>,
    created_at: Timestamp,
    finished_at: Option<Timestamp>,
    recipients: u32,
    #[serde(flatten)]
    counts: Counts,
}

impl<'a> MessageView<'a> {
    fn new(app: &'a AppName, message: &'a MessageSummary) -> Self {
        Self {
            id: message.id,
            app,
            status: message.status,
            reason: message.reason.as_ref().map(StoredReason::explain),
            urgency: message.urgency,
            category: message.category.as_deref(),
            created_at: timestamp(message.id.created_at()),
            finished_at: message.finished_at.map(timestamp),
            recipients: message.recipients,
            counts: message.counts,
        }
    }
}

#[derive(Serialize)]
struct MessageList<'a> {
    messages: Vec<MessageView<'a>>,
    next_cursor: Option<String>,
}

/// Newest first.
pub async fn list(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesRead)?;
    let app = &api.app(&app)?.name;
    let Query(query) = query?;
    if let Some(category) = &query.category {
        check_name("category", category, MAX_CATEGORY_BYTES)?;
    }
    if let Some(user) = &query.user {
        check_name("user", user, MAX_ID_BYTES)?;
    }
    let status = query.status.map(|name| {
        name.parse().map_err(|_| {
            ApiError::must_be_one_of("status", Status::ALL.iter().map(|known| known.name()))
        })
    });
    let filter = MessageFilter {
        status: status.transpose()?,
        category: query.category.map(Into::into),
        user: query.user.map(Into::into),
        from: time("from", query.from.as_deref())?,
        to: time("to", query.to.as_deref())?,
    };
    let page = page_after_id(MESSAGES, query.limit.as_deref(), query.cursor.as_deref())?;
    let store = &api.node.store;
    let found = api.node.ask(store.messages(app, &filter, page)).await?;
    let messages = found.messages.iter();
    let list = MessageList {
        messages: messages
            .map(|message| MessageView::new(app, message))
            .collect(),
        next_cursor: found.next.map(|id| cursor(MESSAGES, &id)),
    };
    Ok(Json(list).into_response())
}

/// Reads a time of a query. The errors of the library can quote it, so they are not passed on.
fn time(name: &str, text: Option<&str>) -> Result<Option<Millis>, ApiError> {
    let time = text.map(str::parse::<Timestamp>).transpose();
    let time = time.map_err(|_| {
        ApiError::invalid_request(format!(
            "{name} must be a time such as 2026-12-29T10:00:00Z"
        ))
    })?;
    Ok(time.map(Timestamp::as_millisecond))
}

/// A delivery that has ended, or one that waits. The stored columns and the story together make the
/// story that callers get.
pub struct DeliveryView<'a>(pub &'a DeliveryRecord);

impl Serialize for DeliveryView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct View<'a> {
            user: &'a str,
            device: Option<&'a str>,
            provider: Option<ProviderKind>,
            status: Status,
            #[serde(skip_serializing_if = "Option::is_none")]
            reason: Option<Explanation<'a>>,
            tries: u32,
            #[serde(skip_serializing_if = "Option::is_none")]
            delivered_at: Option<Timestamp>,
            #[serde(skip_serializing_if = "Option::is_none")]
            opened_at: Option<Timestamp>,
            #[serde(skip_serializing_if = "Option::is_none")]
            read_at: Option<Timestamp>,
            story: Vec<EntryView<'a>>,
        }

        let record = self.0;
        let end = record.finished_at.map(|finished_at| DeliveryEnd {
            status: record.status,
            reason: record.reason.clone(),
            finished_at,
            took: record.took,
            tries: record.tries,
            delivered_at: record.delivered_at,
            opened_at: record.opened_at,
            read_at: record.read_at,
        });
        let view = View {
            user: &record.user,
            device: record.device.as_deref(),
            provider: record.provider,
            status: record.status,
            reason: record.reason.as_ref().map(StoredReason::explain),
            tries: record.tries,
            delivered_at: record.delivered_at.map(timestamp),
            opened_at: record.opened_at.map(timestamp),
            read_at: record.read_at.map(timestamp),
            story: match &end {
                Some(end) => record.story.of_delivery(end),
                None => waiting_story(&record.story),
            },
        };
        view.serialize(serializer)
    }
}

fn waiting_story(story: &Story) -> Vec<EntryView<'_>> {
    // It begins like the story of a message, with the time of its ID.
    let mut entries = story.of_message(MessageId::first_at(0));
    entries.remove(0);
    entries
}

#[derive(Serialize)]
struct MessageWithDeliveries<'a> {
    #[serde(flatten)]
    message: MessageView<'a>,
    story: Vec<EntryView<'a>>,
    deliveries: Vec<DeliveryView<'a>>,
    next_deliveries: Option<String>,
}

/// A message with its story and its first 100 deliveries.
pub async fn read(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesRead)?;
    let app = &api.app(&app)?.name;
    let id = parse(&id, UNKNOWN_MESSAGE)?;
    let page = Page {
        limit: MAX_LIMIT,
        after: None,
    };
    let record = api.node.ask(api.node.store.message(app, id, page)).await?;
    let record = record.ok_or_else(|| ApiError::not_found(UNKNOWN_MESSAGE))?;
    let next = record.next_deliveries.as_ref();
    let message = MessageWithDeliveries {
        message: MessageView::new(app, &record.summary),
        story: record.story.of_message(id),
        deliveries: record.deliveries.iter().map(DeliveryView).collect(),
        next_deliveries: next.map(|next| cursor(DELIVERIES, next)),
    };
    Ok(Json(message).into_response())
}

#[derive(Serialize)]
struct DeliveryList<'a> {
    deliveries: Vec<DeliveryView<'a>>,
    next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tracking: Option<&'static str>,
}

pub async fn deliveries(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id)): Names<(String, String)>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesRead)?;
    let app_config = api.app(&app)?;
    let app = &app_config.name;
    let id = parse(&id, UNKNOWN_MESSAGE)?;
    let Query(query) = query?;
    let page: Page<DeliveryCursor> =
        page(DELIVERIES, query.limit.as_deref(), query.cursor.as_deref())?;
    // The databases refuse U+0000, which only a cursor that somebody wrote can have.
    let has_null = |(user, device): &DeliveryCursor| user.contains('\0') || device.contains('\0');
    if page.after.as_ref().is_some_and(has_null) {
        return Err(ApiError::invalid_cursor());
    }
    let record = api.node.ask(api.node.store.message(app, id, page)).await?;
    let record = record.ok_or_else(|| ApiError::not_found(UNKNOWN_MESSAGE))?;
    let next = record.next_deliveries.as_ref();
    let list = DeliveryList {
        deliveries: record.deliveries.iter().map(DeliveryView).collect(),
        next_cursor: next.map(|next| cursor(DELIVERIES, next)),
        tracking: (!app_config.is_on(Feature::Tracking)).then_some("unknown"),
    };
    Ok(Json(list).into_response())
}

#[derive(Serialize)]
struct CancelledMessage {
    id: MessageId,
    status: Status,
    cancelled: u32,
    not_cancelled: u32,
}

/// Ends what no node is sending.
pub async fn cancel(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = &api.app(&app)?.name;
    let id = parse(&id, UNKNOWN_MESSAGE)?;
    match api.node.ask(api.node.store.cancel(app, id)).await? {
        Cancelled::NotFound => Err(ApiError::not_found(UNKNOWN_MESSAGE)),
        Cancelled::Finished => Err(ApiError::already_finished()),
        Cancelled::Sending => Err(ApiError::already_sending()),
        Cancelled::Done {
            status,
            cancelled,
            not_cancelled,
        } => {
            let message = CancelledMessage {
                id,
                status,
                cancelled,
                not_cancelled,
            };
            Ok(Json(message).into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::header;
    use kitchen_telemetry::testing::Logs;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::{TestAnswer, TestApi, json_request},
        message::Ended,
        reason::Reason,
        store::{Finished, NewWait, Partial, Results},
        story::Entry,
        testing::{APP, ended, message, user},
    };

    const PATH: &str = "/v1/apps/shop/messages";
    const BATCH_PATH: &str = "/v1/apps/shop/messages/batch";
    const CREATED_AT: Millis = 1_798_538_400_012;
    const TRACE: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

    fn body() -> Value {
        json!({ "to": { "user": "ann" }, "title": "hunter2" })
    }

    fn id() -> MessageId {
        MessageId::first_at(CREATED_AT)
    }

    async fn send_with(api: &TestApi, path: &str, body: Value, header: (&str, &str)) -> TestAnswer {
        let mut request = json_request("POST", path, body);
        let name: header::HeaderName = header.0.parse().unwrap();
        request
            .headers_mut()
            .insert(name, header.1.parse().unwrap());
        api.send(request).await
    }

    #[tokio::test]
    async fn answers_with_the_ids_in_the_order_of_the_request() {
        let api = TestApi::new().await;
        let answer = api.send_json("POST", PATH, body()).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        let id = api.messages().await[0].id;
        assert_eq!(answer.body, json!({ "id": id }));

        let mut urgent = body();
        urgent["urgency"] = "urgent".into();
        let batch = json!({ "messages": [body(), urgent, body()] });
        let answer = api.send_json("POST", BATCH_PATH, batch).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        let stored = &api.messages().await[1..];
        let ids = stored.iter();
        let ids: Vec<_> = ids.map(|message| json!({ "id": message.id })).collect();
        assert_eq!(answer.body, json!({ "messages": ids }));
        assert_eq!(stored[1].urgency, Urgency::Urgent);
    }

    #[tokio::test]
    async fn a_repeated_request_gets_the_first_answer() {
        let api = TestApi::new().await;
        let batch = json!({ "messages": [body(), body()] });
        for (path, body, key) in [(PATH, body(), "order-7"), (BATCH_PATH, batch, "orders")] {
            let header = (IDEMPOTENCY_KEY, key);
            let first = send_with(&api, path, body.clone(), header).await;
            assert_eq!(first.status, StatusCode::ACCEPTED);
            let repeated = send_with(&api, path, body, header).await;
            assert_eq!(
                (repeated.status, repeated.body),
                (StatusCode::OK, first.body)
            );
        }
        assert_eq!(api.messages().await.len(), 3);
    }

    #[tokio::test]
    async fn an_idempotency_key_belongs_to_one_request() {
        let api = TestApi::new().await;
        let longest = "x".repeat(255);
        let answer = send_with(&api, PATH, body(), (IDEMPOTENCY_KEY, &longest)).await;
        assert_eq!(answer.status, StatusCode::ACCEPTED);
        let mut other_body = body();
        other_body["title"] = "Hello".into();
        for (path, body) in [
            (PATH, other_body),
            (BATCH_PATH, json!({ "messages": [body()] })),
        ] {
            let answer = send_with(&api, path, body, (IDEMPOTENCY_KEY, &longest)).await;
            assert_eq!(answer.status, StatusCode::CONFLICT);
            assert_eq!(answer.code(), "idempotency_conflict");
        }
        for key in ["", "order 7", "x\ty", &"x".repeat(256)] {
            let answer = send_with(&api, PATH, body(), (IDEMPOTENCY_KEY, key)).await;
            assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(answer.message().starts_with("Idempotency-Key must"));
        }
        assert_eq!(api.messages().await.len(), 1);
    }

    #[tokio::test]
    async fn keeps_a_trace_that_is_recorded() {
        let api = TestApi::new().await;
        let mut connection = api.database.connect().await;
        let not_recorded = TRACE.replace("-01", "-00");
        for (header, expected) in [
            (TRACE, Some(TRACE)),
            (&not_recorded, None),
            ("hunter2", None),
            (&TRACE.to_uppercase(), None),
            (&format!("{TRACE}-01"), None),
        ] {
            let answer = send_with(&api, PATH, body(), ("traceparent", header)).await;
            assert_eq!(answer.status, StatusCode::ACCEPTED);
            let newest = "SELECT traceparent FROM open_messages ORDER BY id DESC LIMIT 1";
            let trace: Option<String> = sqlx::query_scalar(newest)
                .fetch_one(&mut connection)
                .await
                .unwrap();
            assert_eq!(trace.as_deref(), expected, "{header}");
        }
    }

    #[tokio::test]
    async fn a_message_must_fit_all_providers() {
        let api = TestApi::new().await;
        let mut large = body();
        large["text"] = "x".repeat(5000).into();
        let batch = json!({ "messages": [body(), large] });
        for (path, body, message) in [
            (PATH, large, "the message has "),
            (BATCH_PATH, batch, "messages[1]: the message has "),
        ] {
            let answer = api.send_json("POST", path, body).await;
            assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(answer.code(), "payload_too_large");
            assert!(answer.message().starts_with(message), "{}", answer.body);
            let limit = " bytes for apns, which allows 4096";
            assert!(answer.message().ends_with(limit), "{}", answer.body);
        }
        assert!(api.messages().await.is_empty());
    }

    #[tokio::test]
    async fn each_path_needs_its_permission_and_an_app_of_the_key() {
        let message = format!("{PATH}/{}", id());
        for (method, path, permission) in [
            ("POST", PATH, Permission::MessagesSend),
            ("POST", BATCH_PATH, Permission::MessagesSend),
            ("GET", PATH, Permission::MessagesRead),
            ("GET", &message, Permission::MessagesRead),
            (
                "GET",
                &format!("{message}/deliveries"),
                Permission::MessagesRead,
            ),
            (
                "POST",
                &format!("{message}/cancel"),
                Permission::MessagesSend,
            ),
        ] {
            let all = Permission::ALL.iter().copied();
            let api = TestApi::with_permissions(all.filter(|other| *other != permission)).await;
            let answer = api.send_json(method, path, body()).await;
            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(
                answer.message(),
                format!("this needs the permission {}", permission.name())
            );
            for app in ["bare", "unknown"] {
                let path = path.replace(APP, app);
                let answer = api.send_json(method, &path, body()).await;
                assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
                assert_eq!(answer.code(), "unknown_app");
            }
        }
    }

    async fn record(api: &TestApi, results: Results) {
        let recorded = api.node.store.record_now(results).await.unwrap();
        assert!(recorded.lost.is_empty());
    }

    /// Stores a message for these users that has ended, with one delivery each.
    async fn end(api: &TestApi, users: &[&str], category: &str) -> MessageId {
        let new = Message {
            category: Some(category.into()),
            ..message(users.iter().map(|name| user(name)))
        };
        let message = api.accept(new, true).await;
        let deliveries = users
            .iter()
            .map(|user| ended(user, "phone", Status::Accepted, None));
        let finished = Finished {
            message: Arc::clone(&message),
            finished_at: message.id.created_at() + 298,
            deliveries: deliveries.collect(),
        };
        let results = Results {
            finished: vec![finished],
            ..Results::default()
        };
        record(api, results).await;
        message.id
    }

    /// The message that the design shows: accepted at the second try, while another device waits.
    #[tokio::test]
    async fn shows_a_message_with_its_story_and_deliveries() {
        let api = TestApi::new().await;
        let until = CREATED_AT + 60_000;
        let mut story = Story::default();
        story.push(Entry::tried(CREATED_AT + 8, 1));
        story.push(Entry::waiting(
            CREATED_AT + 59,
            Reason::NoAnswer,
            Some(until),
        ));
        let new = Message {
            id: id(),
            category: Some("orders".into()),
            ..message([user("ann")])
        };
        let message = api.accept(new, true).await;
        let accepted = Ended {
            tries: 2,
            finished_at: CREATED_AT + 60_298,
            took: Some(60),
            story: story.clone(),
            ..ended("ann", "phone", Status::Accepted, None)
        };
        let waiting = NewWait {
            message: Arc::clone(&message),
            user: "ann".into(),
            device: "tablet".into(),
            provider: Some(ProviderKind::Apns),
            due_at: until,
            reason: Reason::NoAnswer,
            tries: 1,
            story,
            was_waiting: false,
        };
        let partial = Partial {
            message,
            deliveries: vec![accepted],
            were_waiting: false,
            gives_up_lease: true,
        };
        let results = Results {
            partial: vec![partial],
            waits: vec![waiting],
            ..Results::default()
        };
        record(&api, results).await;

        let answer = api.call("GET", &format!("{PATH}/{}", id())).await;
        assert_eq!(answer.status, StatusCode::OK);
        let first_steps = [
            json!({ "at": "2026-12-29T10:00:00.02Z", "step": "sent" }),
            json!({
                "at": "2026-12-29T10:00:00.071Z",
                "step": "waiting",
                "until": "2026-12-29T10:01:00.012Z",
                "reason": Reason::NoAnswer.explain(),
            }),
        ];
        let last_steps = [
            json!({ "at": "2026-12-29T10:01:00.25Z", "step": "retried", "try": 2 }),
            json!({ "at": "2026-12-29T10:01:00.31Z", "step": "accepted" }),
        ];
        let all_steps = [first_steps.as_slice(), &last_steps].concat();
        let expected = json!({
            "id": id(),
            "app": "shop",
            "status": "waiting",
            "urgency": "normal",
            "category": "orders",
            "created_at": "2026-12-29T10:00:00.012Z",
            "finished_at": null,
            "recipients": 1,
            "accepted": 1,
            "failed": 0,
            "stopped": 0,
            "story": [{ "at": "2026-12-29T10:00:00.012Z", "step": "queued" }],
            "deliveries": [
                {
                    "user": "ann",
                    "device": "phone",
                    "provider": "apns",
                    "status": "accepted",
                    "tries": 2,
                    "story": all_steps,
                },
                {
                    "user": "ann",
                    "device": "tablet",
                    "provider": "apns",
                    "status": "waiting",
                    "reason": Reason::NoAnswer.explain(),
                    "tries": 1,
                    "story": first_steps,
                },
            ],
            "next_deliveries": null,
        });
        assert_eq!(answer.body, expected);
    }

    #[tokio::test]
    async fn shows_the_deliveries_after_a_cursor() {
        let api = TestApi::new().await;
        let users: Vec<_> = (0..101).map(|number| format!("{number:03}")).collect();
        let users: Vec<_> = users.iter().map(String::as_str).collect();
        let path = format!("{PATH}/{}", end(&api, &users, "orders").await);
        let names = |answer: &TestAnswer| -> Vec<String> {
            let deliveries = answer.body["deliveries"].as_array().unwrap().iter();
            let names = deliveries.map(|delivery| delivery["user"].as_str().unwrap().to_owned());
            names.collect()
        };
        let message = api.call("GET", &path).await;
        assert_eq!(names(&message), users[..100]);
        let next = message.body["next_deliveries"].as_str().unwrap();
        let last = format!("{path}/deliveries?cursor={next}");
        let answer = api.call("GET", &last).await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(names(&answer), users[100..]);
        assert_eq!(answer.body["next_cursor"], Value::Null);
        let answer = api.call("GET", &format!("{path}/deliveries?limit=1")).await;
        assert_eq!(names(&answer), users[..1]);
        assert_ne!(answer.body["next_cursor"], Value::Null);
    }

    #[tokio::test]
    async fn lists_messages_with_filters() {
        let api = TestApi::new().await;
        let first = end(&api, &["ann b"], "orders").await;
        let second = end(&api, &["bob"], "news").await;
        let ids = |answer: &TestAnswer| -> Vec<Value> {
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
            let messages = answer.body["messages"].as_array().unwrap().iter();
            messages.map(|message| message["id"].clone()).collect()
        };
        for (query, expected) in [
            ("", &[second, first][..]),
            ("status=accepted", &[second, first]),
            ("status=failed", &[]),
            ("category=orders", &[first]),
            ("user=ann%20b", &[first]),
            ("from=2020-01-01T00:00:00Z", &[second, first]),
            ("from=2100-01-01T00:00:00Z", &[]),
            ("to=2020-01-01T00:00:00Z", &[]),
            ("category=orders&user=bob", &[]),
        ] {
            let answer = api.call("GET", &format!("{PATH}?{query}")).await;
            let expected: Vec<_> = expected.iter().map(|id| json!(id)).collect();
            assert_eq!(ids(&answer), expected, "{query}");
            assert_eq!(answer.body["next_cursor"], Value::Null);
        }

        let answer = api.call("GET", &format!("{PATH}?limit=1")).await;
        assert_eq!(ids(&answer), [json!(second)]);
        let message = &answer.body["messages"][0];
        assert_eq!(message["accepted"], 1);
        assert!(message.get("deliveries").is_none() && message.get("reason").is_none());
        let next = answer.body["next_cursor"].as_str().unwrap();
        let answer = api.call("GET", &format!("{PATH}?cursor={next}")).await;
        assert_eq!(ids(&answer), [json!(first)]);
    }

    #[tokio::test]
    async fn refuses_a_query_that_it_does_not_know() {
        let api = TestApi::new().await;
        let message = format!("{PATH}/{}/deliveries", id());
        let other_list = cursor(MESSAGES, &id());
        let null = cursor(DELIVERIES, &("ann\0", ""));
        for (path, query, code) in [
            (PATH, "status=done", "invalid_request"),
            (PATH, "limit=0", "invalid_request"),
            (PATH, "limit=101", "invalid_request"),
            (PATH, "limit=many", "invalid_request"),
            (PATH, "from=yesterday", "invalid_request"),
            (PATH, "user=", "invalid_request"),
            (PATH, "user=a%00", "invalid_request"),
            (PATH, "category=a%00", "invalid_request"),
            (PATH, "sort=id", "invalid_request"),
            (PATH, "cursor=x", "invalid_cursor"),
            (&message, "status=accepted", "invalid_request"),
            (&message, "limit=101", "invalid_request"),
            (&message, &format!("cursor={other_list}"), "invalid_cursor"),
            (&message, &format!("cursor={null}"), "invalid_cursor"),
        ] {
            let answer = api.call("GET", &format!("{path}?{query}")).await;
            assert_eq!(answer.code(), code, "{query}");
            let status = if code == "invalid_cursor" {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            assert_eq!(answer.status, status, "{query}");
        }
    }

    #[tokio::test]
    async fn the_error_of_a_query_quotes_nothing_of_it() {
        let api = TestApi::new().await;
        let deliveries = format!("{PATH}/{}/deliveries", id());
        let queries = [
            (PATH, "hunter2=1"),
            (PATH, "from=2026-12-29T10:00:00hunter2"),
            (PATH, "to=2026-12-29T10:00:00Z,%20expected%20hunter2"),
            (&deliveries, "hunter2=1"),
            ("/v1/event-batches", "hunter2=1"),
        ];
        for (path, query) in queries {
            let answer = api.call("GET", &format!("{path}?{query}")).await;
            assert_eq!(answer.code(), "invalid_request", "{query}");
            assert!(!answer.message().contains("hunter2"), "{}", answer.body);
        }
    }

    #[tokio::test]
    async fn the_error_of_a_query_names_what_is_wrong() {
        let api = TestApi::new().await;
        for (query, message) in [
            ("limit=many", "limit must be from 1 to 100"),
            (
                "from=yesterday",
                "from must be a time such as 2026-12-29T10:00:00Z",
            ),
            ("to=", "to must be a time such as 2026-12-29T10:00:00Z"),
            (
                "sort=id",
                "the query has an unknown parameter, expected one of `status`, `category`, `user`, \
                 `from`, `to`, `limit`, `cursor`",
            ),
            ("user=ann&user=bob", "the query has a parameter twice"),
        ] {
            let answer = api.call("GET", &format!("{PATH}?{query}")).await;
            assert_eq!(answer.message(), message, "{query}");
        }
    }

    #[tokio::test]
    async fn a_message_that_is_not_there_is_not_found() {
        let api = TestApi::new().await;
        let missing = id().to_string();
        for id in [&missing, "7", "evt_00000000000000000000000000000000"] {
            for (method, path) in [("GET", ""), ("GET", "/deliveries"), ("POST", "/cancel")] {
                let answer = api.call(method, &format!("{PATH}/{id}{path}")).await;
                assert_eq!(answer.status, StatusCode::NOT_FOUND);
                assert_eq!(answer.code(), "not_found");
            }
        }
    }

    #[tokio::test]
    async fn cancels_what_is_not_being_sent() {
        let api = TestApi::new().await;
        let cancel = async |id| api.call("POST", &format!("{PATH}/{id}/cancel")).await;
        let queued = api.accept(message([user("ann"), user("bob")]), false).await;
        let answer = cancel(queued.id).await;
        let expected = json!({
            "id": queued.id,
            "status": "cancelled",
            "cancelled": 2,
            "not_cancelled": 0,
        });
        assert_eq!((answer.status, answer.body), (StatusCode::OK, expected));
        let sending = api.accept(message([user("ann")]), true).await;
        for (id, code) in [
            (queued.id, "already_finished"),
            (sending.id, "already_sending"),
        ] {
            let answer = cancel(id).await;
            assert_eq!(answer.status, StatusCode::CONFLICT);
            assert_eq!(answer.code(), code);
        }
    }

    #[tokio::test]
    async fn an_outage_shows_no_content() {
        let (logs, _guards) = Logs::collect();
        let api = TestApi::new().await;
        api.node.store.close().await;
        let message = format!("{PATH}/{}", id());
        for (method, path) in [
            ("POST", PATH),
            ("GET", PATH),
            ("GET", &message),
            ("GET", &format!("{message}/deliveries")),
            ("POST", &format!("{message}/cancel")),
        ] {
            let answer = api.send_json(method, path, body()).await;
            assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(answer.code(), "unavailable");
            assert_eq!(answer.headers[header::RETRY_AFTER], "1");
            assert!(!answer.body.to_string().contains("hunter2"));
        }
        let lines = logs.lines();
        assert!(
            !lines.iter().any(|line| line.contains("hunter2")),
            "{lines:?}"
        );
    }
}
