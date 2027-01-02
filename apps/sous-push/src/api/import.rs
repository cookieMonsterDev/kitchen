//! The import of devices from Firebase. See `store/import.rs` for why it needs no state.

use std::{mem, sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::time::Instant;

use super::{
    Api,
    admission::Caller,
    device_request::{Attributes, Facts, MAX_TOKEN_BYTES, check_platform},
    error::{ApiError, Message},
    id::Names,
    message_request::MAX_BODY_BYTES,
    request::{List, Text, UnreadRequest, check_name, hint},
    topics::MAX_TOPIC_BYTES,
};
use crate::{
    config::{App, Permission},
    message::{Address, FcmId},
    providers::{DeviceTopics, FirebaseTopics, TopicsError},
    reason::Reason,
    store::{ImportOutcome, NewImport},
};

const MAX_ROWS: usize = 1000;

/// A device has no more in Firebase.
const MAX_TOPICS: usize = 2000;

/// How long a request reads topics. It leaves time to store them before the time of the request ends.
const TOPICS_TIME: Duration = Duration::from_secs(20);

/// Devices with their topics are stored in parts of this many, so that a repeat goes on where the time
/// of a request ended.
const ROWS_WITH_TOPICS: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRequest<'a> {
    /// Each one is read on its own, so that a wrong one does not stop the others.
    #[serde(borrow)]
    rows: List<&'a RawValue, MAX_ROWS>,
    read_topics: Option<bool>,
}

/// It has a token or an installation ID.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRow<'a> {
    #[serde(borrow)]
    token: Option<Text<'a>>,
    fid: Option<Text<'a>>,
    user: Text<'a>,
    platform: Text<'a>,
    topics: Option<List<Text<'a>, MAX_TOPICS>>,
    language: Option<Text<'a>>,
    time_zone: Option<Text<'a>>,
    app_version: Option<Text<'a>>,
    attributes: Option<Attributes<'a>>,
}

#[derive(Default, Serialize)]
struct ImportView {
    imported: usize,
    known: usize,
    invalid: Vec<InvalidRow>,
}

/// The message never quotes the row, because it has an address.
#[derive(Serialize)]
struct InvalidRow {
    /// The position in the request, from 0.
    row: usize,
    code: &'static str,
    message: Message,
}

impl InvalidRow {
    fn new(row: usize, error: ApiError) -> Self {
        Self {
            row,
            code: error.code(),
            message: error.into_message(),
        }
    }
}

/// A device with its position in the request.
type Row = (usize, NewImport);

pub fn routes() -> Router<Arc<Api>> {
    Router::new().route("/devices/import", post(import))
}

async fn import(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    let app = api.app(&app)?;
    let topics = api.node.providers.firebase_topics(app);
    let topics = topics.ok_or_else(|| ApiError::feature_off("fcm", &app.name, "fcm"))?;

    let body = request.read(MAX_BODY_BYTES).await?;
    let request: ImportRequest = body.parse()?;
    if request.rows.is_too_long() {
        let message = format!("a request can have at most {MAX_ROWS} rows");
        return Err(ApiError::invalid_request(message));
    }
    let must_read_topics = request.read_topics == Some(true);
    let mut view = ImportView::default();
    let mut rows = Vec::new();
    for (index, row) in request.rows.0.into_iter().enumerate() {
        match read_row(app, row) {
            Ok(import) => rows.push((index, import)),
            Err(error) => view.invalid.push(InvalidRow::new(index, error)),
        }
    }
    drop(body);

    if must_read_topics {
        import_with_topics(&api, app, &topics, rows, &mut view).await?;
    } else {
        store(&api, app, rows, &mut view).await?;
    }
    view.invalid.sort_by_key(|invalid| invalid.row);
    Ok(Json(view).into_response())
}

fn read_row(app: &App, row: &RawValue) -> Result<NewImport, ApiError> {
    let row: ImportRow =
        serde_json::from_str(row.get()).map_err(|error| ApiError::invalid_request(hint(&error)))?;
    let (field, id, kind) = match (row.token, row.fid) {
        (Some(token), None) => ("token", token, FcmId::Token),
        (None, Some(fid)) => ("fid", fid, FcmId::Fid),
        _ => {
            let message = "a row must have either `token` or `fid`";
            return Err(ApiError::invalid_request(message));
        }
    };
    check_name(field, &id, MAX_TOKEN_BYTES)?;
    let platform = check_platform(&row.platform)?;
    let topics = row.topics.map_or(Vec::new(), |topics| topics.0);
    if topics.len() > MAX_TOPICS {
        let message = format!("a row can have at most {MAX_TOPICS} topics");
        return Err(ApiError::invalid_request(message));
    }
    for topic in &topics {
        check_name("a topic", topic, MAX_TOPIC_BYTES)?;
    }
    let id = id.into();
    let address = Address::Fcm { id, kind };
    // The same in every import, and it does not show the address.
    let hash = BASE64_URL_SAFE_NO_PAD.encode(address.hash(&app.name));
    let device = format!("fcm-{hash}").into();
    let facts = Facts {
        language: row.language,
        time_zone: row.time_zone,
        app_version: row.app_version,
        attributes: row.attributes,
    };
    Ok(NewImport {
        registration: facts.check(app, row.user.into(), device, platform, address)?,
        topics: topics.into_iter().map(Into::into).collect(),
    })
}

/// Adds the topics that the devices have in Firebase. Those that are here already cost no request to
/// Google.
async fn import_with_topics(
    api: &Api,
    app: &App,
    topics: &FirebaseTopics<'_>,
    rows: Vec<Row>,
    view: &mut ImportView,
) -> Result<(), ApiError> {
    let deadline = Instant::now() + TOPICS_TIME;
    let registrations = rows.iter().map(|(_, import)| &import.registration);
    let is_known = api.node.store.known_devices(&app.name, registrations);
    let is_known = api.node.ask(is_known).await?;
    view.known += is_known.iter().filter(|is_known| **is_known).count();
    let new = rows.into_iter().zip(is_known);
    let mut new: Vec<_> = new
        .filter_map(|(row, is_known)| (!is_known).then_some(row))
        .collect();

    while !new.is_empty() {
        let later = new.split_off(ROWS_WITH_TOPICS.min(new.len()));
        let part = mem::replace(&mut new, later);
        let addresses = part
            .iter()
            .map(|(_, import)| import.registration.address.text());
        let addresses: Vec<_> = addresses.collect();
        let found = topics.read(&addresses, deadline).await;
        let found = found.map_err(topics_error)?;
        let mut rows = Vec::with_capacity(part.len());
        for ((index, mut import), found) in part.into_iter().zip(found) {
            match add_topics(&mut import, found) {
                Ok(()) => rows.push((index, import)),
                Err(error) => view.invalid.push(InvalidRow::new(index, error)),
            }
        }
        store(api, app, rows, view).await?;
    }
    Ok(())
}

fn add_topics(import: &mut NewImport, found: DeviceTopics) -> Result<(), ApiError> {
    let topics = match found {
        DeviceTopics::Topics(topics) => topics,
        DeviceTopics::Gone => {
            let message = "Firebase does not know this address any more";
            return Err(ApiError::invalid_row(Reason::DeviceGone, message));
        }
        DeviceTopics::Invalid => {
            let message = "Firebase says that this is no address of the project";
            return Err(ApiError::invalid_row(Reason::AddressInvalid, message));
        }
    };
    for topic in &topics {
        check_name("a topic in Firebase", topic, MAX_TOPIC_BYTES)?;
    }
    import.topics.extend(topics);
    Ok(())
}

fn topics_error(error: TopicsError) -> ApiError {
    match error {
        TopicsError::Refused => ApiError::credentials_refused(
            "Google refuses the service account of this app, or does not let it read topics; give it \
             the role Firebase Cloud Messaging API Admin, or import without `read_topics`",
        ),
        TopicsError::Unavailable(wait) => ApiError::firebase_unavailable(wait),
    }
}

async fn store(
    api: &Api,
    app: &App,
    rows: Vec<Row>,
    view: &mut ImportView,
) -> Result<(), ApiError> {
    let (indexes, imports): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    let outcomes = api
        .node
        .ask(api.node.store.import(&app.name, imports))
        .await?;
    for (index, outcome) in indexes.into_iter().zip(outcomes) {
        match outcome {
            ImportOutcome::Imported => view.imported += 1,
            ImportOutcome::Known => view.known += 1,
            ImportOutcome::TooManyDevices => {
                let message = "the user has 100 devices already, and more are not possible";
                let error = ApiError::invalid_row(Reason::TooManyDevices, message);
                view.invalid.push(InvalidRow::new(index, error));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use super::*;
    use crate::{api::testing::TestApi, testing::APP};

    const PATH: &str = "/v1/apps/shop/devices/import";

    fn row(token: &str, fields: Value) -> Value {
        let mut row = json!({ "token": token, "user": "ann", "platform": "android" });
        for (name, value) in fields.as_object().unwrap() {
            row[name] = value.clone();
        }
        row
    }

    async fn import(api: &TestApi, rows: Value) -> Value {
        let answer = api.send_json("POST", PATH, json!({ "rows": rows })).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.body
    }

    #[tokio::test]
    async fn imports_a_device_once() {
        let api = TestApi::new().await;
        let rows = json!([
            row(
                "a",
                json!({
                    "platform": "ios",
                    "topics": ["news"],
                    "language": "de-CH",
                    "time_zone": "Europe/Zurich",
                    "app_version": "3.2.1",
                    "attributes": { "plan": "pro" },
                })
            ),
            { "fid": "b", "user": "bob", "platform": "android" },
        ]);
        let expected = json!({ "imported": 2, "known": 0, "invalid": [] });
        assert_eq!(import(&api, rows.clone()).await, expected);
        let expected = json!({ "imported": 0, "known": 2, "invalid": [] });
        assert_eq!(import(&api, rows).await, expected);

        let devices = api.node.store.devices(&APP.into(), "ann").await.unwrap();
        let [device] = &devices[..] else {
            panic!("{devices:?}");
        };
        let hash = device.id.strip_prefix("fcm-").unwrap();
        assert_eq!(hash.len(), 22);
        let path = format!("/v1/apps/shop/users/ann/devices/{}", device.id);
        let device = api.call("GET", &path).await.body;
        assert_eq!(device["provider"], "fcm");
        assert_eq!(device["platform"], "ios");
        assert_eq!(device["language"], "de-CH");
        assert_eq!(device["attributes"], json!({ "plan": "pro" }));
        let topics = api.call("GET", "/v1/apps/shop/users/ann/topics").await;
        assert_eq!(topics.body, json!({ "topics": [{ "topic": "news" }] }));
    }

    #[tokio::test]
    async fn an_invalid_row_does_not_stop_the_others() {
        let api = TestApi::new().await;
        let long = "x".repeat(MAX_TOPIC_BYTES + 1);
        let many = vec!["a"; MAX_TOPICS + 1];
        let cases = [
            (json!("hunter2"), "expected an object"),
            (json!({}), "missing field `user`"),
            (row("hunter2", json!({ "user": null })), "expected"),
            (
                row("hunter2", json!({ "user": "" })),
                "the ID of the user must",
            ),
            (
                row("hunter2", json!({ "tokens": 1 })),
                "expected one of `token`",
            ),
            (
                row("hunter2", json!({ "fid": "hunter2" })),
                "a row must have either",
            ),
            (
                json!({ "user": "ann", "platform": "ios" }),
                "a row must have either",
            ),
            (row("", json!({})), "token must have 1 to 4096 bytes"),
            (
                row("hunter2", json!({ "platform": "symbian" })),
                "platform must be",
            ),
            (
                row("hunter2", json!({ "topics": [long] })),
                "a topic must have",
            ),
            (
                row("hunter2", json!({ "topics": many })),
                "a row can have at most 2000",
            ),
            (
                row("hunter2", json!({ "language": "Deutsch!" })),
                "language must be",
            ),
            (
                row("hunter2", json!({ "time_zone": "CET+1" })),
                "time_zone must be",
            ),
            (
                row("hunter2", json!({ "app_version": "" })),
                "app_version must have",
            ),
            (
                row("hunter2", json!({ "attributes": { "a": [] } })),
                "expected text",
            ),
        ];
        let mut rows: Vec<_> = cases.iter().map(|(row, _)| row.clone()).collect();
        rows.push(row("good", json!({})));

        let answer = import(&api, rows.into()).await;

        assert_eq!(answer["imported"], 1);
        assert!(!answer.to_string().contains("hunter2"), "{answer}");
        let invalid = answer["invalid"].as_array().unwrap();
        assert_eq!(invalid.len(), cases.len(), "{answer}");
        for (index, (invalid, (_, problem))) in invalid.iter().zip(cases).enumerate() {
            assert_eq!(invalid["row"], index);
            assert_eq!(invalid["code"], "invalid_request");
            let message = invalid["message"].as_str().unwrap();
            assert!(message.contains(problem), "{message}, not {problem}");
        }
    }

    #[tokio::test]
    async fn says_when_a_user_has_too_many_devices() {
        let api = TestApi::new().await;
        let rows = (0..101).map(|number| row(&number.to_string(), json!({})));
        let answer = import(&api, rows.collect()).await;
        assert_eq!(answer["imported"], 100);
        let invalid = &answer["invalid"][0];
        assert_eq!(invalid["row"], 100);
        assert_eq!(invalid["code"], "too_many_devices");
    }

    #[tokio::test]
    async fn refuses_a_request_that_is_wrong_as_a_whole() {
        let api = TestApi::new().await;
        let many = vec![json!({}); MAX_ROWS + 1];
        for (body, problem) in [
            (json!({}), "missing field `rows`"),
            (json!({ "rows": many }), "at most 1000 rows"),
            (json!({ "rows": [], "read_topics": "yes" }), "expected"),
        ] {
            let answer = api.send_json("POST", PATH, body).await;
            assert_eq!(answer.code(), "invalid_request");
            assert!(answer.message().contains(problem), "{}", answer.message());
        }
        let nothing = json!({ "imported": 0, "known": 0, "invalid": [] });
        assert_eq!(import(&api, json!([])).await, nothing);

        let bare = "/v1/apps/bare/devices/import";
        let answer = api.send_json("POST", bare, json!({ "rows": [] })).await;
        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "feature_off");

        let api = TestApi::with_permissions([Permission::UsersRead]).await;
        let answer = api.send_json("POST", PATH, json!({ "rows": [] })).await;
        assert_eq!(answer.code(), "forbidden");
    }

    #[test]
    fn a_device_needs_topics_that_can_be_stored() {
        let app = App::for_tests(APP);
        let new = || {
            let text = row("hunter2", json!({ "topics": ["own"] })).to_string();
            read_row(&app, &RawValue::from_string(text).unwrap()).unwrap()
        };
        let mut import = new();
        let found = DeviceTopics::Topics(vec!["news".into()]);
        add_topics(&mut import, found).unwrap();
        assert_eq!(import.topics, ["own".into(), "news".into()]);

        let long = "x".repeat(MAX_TOPIC_BYTES + 1);
        for (found, code) in [
            (DeviceTopics::Gone, "device_gone"),
            (DeviceTopics::Invalid, "address_invalid"),
            (DeviceTopics::Topics(vec![long.into()]), "invalid_request"),
        ] {
            let error = add_topics(&mut new(), found).unwrap_err();
            assert_eq!(error.code(), code);
        }
    }
}
