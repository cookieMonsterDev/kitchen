//! A user has read something: what waits ends, and its notifications disappear from the other devices.

use std::{collections::BTreeSet, mem, sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::State,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use tokio::{sync::Semaphore, time::sleep};
use tracing::warn;

use super::{
    Api, CLIENT_READ,
    admission::Caller,
    client_tokens::{Client, ClientScope},
    error::ApiError,
    id::Names,
    message_request::{MAX_ID_BYTES, MAX_REPLACE_KEY_BYTES},
    node::Node,
    request::{List, Text, UnreadRequest, check_name},
};
use crate::{
    clears,
    config::{App, Feature, Permission},
    message::{Message, Positions, Recipient},
    model::{Lane, MessageId, ReplaceId, Urgency, millis, now},
    rich,
    rules::grouping::{MAX_GROUP_BYTES, counter_name},
    shutdown::Shutdown,
    store::{ReadOutcome, ReadReport, StoreError, WhatWasRead},
    story::Story,
};

const MAX_MESSAGES: usize = 100;

/// Plenty for the IDs of 100 messages.
const MAX_BODY_BYTES: usize = 16 * 1024;

/// How long a provider has to deliver a silent update. Later, the next notification clears.
const SILENT_LIFE: Duration = Duration::from_hours(1);

/// When to look again at messages that a node was sending when the user read them. Most take less than a
/// second, and a try that hangs ends in a minute.
const PAUSES: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(8),
    Duration::from_secs(30),
    Duration::from_mins(1),
];

/// Reports with a second look at the same time. Without a place, there is none, and the devices only
/// clear these messages when the user reports them again.
static SECOND_LOOKS: Semaphore = Semaphore::const_new(1_000);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRequest<'a> {
    #[serde(borrow)]
    messages: Option<List<Text<'a>, MAX_MESSAGES>>,
    replace_key: Option<Text<'a>>,
    group: Option<Text<'a>>,
}

#[derive(Serialize)]
struct ReadView {
    stopped: u64,
    cleared: u32,
}

pub fn routes() -> Router<Arc<Api>> {
    Router::new().route("/users/{user}/read", post(read_user))
}

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new().route(CLIENT_READ, post(read_own))
}

async fn read_user(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, user)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::UsersWrite)?;
    let app = api.app(&app)?;
    check_name("the ID of the user", &user, MAX_ID_BYTES)?;
    read(&api, app, &user, None, request).await
}

async fn read_own(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    if !client.can(ClientScope::Read) {
        return Err(ApiError::forbidden(ClientScope::Read.name()));
    }
    check_name("the ID of the user", &client.user, MAX_ID_BYTES)?;
    let app = api.app(&client.app)?;
    read(&api, app, &client.user, client.device.as_deref(), request).await
}

/// `device` is where the user read it, if that is known. The app there clears it by itself.
async fn read(
    api: &Api,
    app: &App,
    user: &str,
    device: Option<&str>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    let body = request.read(MAX_BODY_BYTES).await?;
    let what = check(app, body.parse()?)?;
    drop(body);
    let report = ReadReport {
        app: app.name.clone(),
        user: user.into(),
        what,
        at: now(),
        clears: app.is_on(Feature::ClearEverywhere),
    };
    let reader = Reader {
        node: api.node.clone(),
        device: device.map(Into::into),
        sends_silent: app.clear_everywhere.is_some_and(|it| it.silent_updates),
    };
    let outcome = reader.record(&report).await?;
    let view = ReadView {
        stopped: outcome.stopped,
        cleared: outcome.cleared,
    };
    if !outcome.held.is_empty()
        && !api.node.shutdown.stop.is_cancelled()
        && let Ok(place) = SECOND_LOOKS.try_acquire()
    {
        let shutdown = api.node.shutdown.clone();
        api.node.tasks.spawn(async move {
            reader.look_again(report, outcome.held, &shutdown).await;
            drop(place);
        });
    }
    Ok(Json(view).into_response())
}

fn check(app: &App, request: ReadRequest<'_>) -> Result<WhatWasRead, ApiError> {
    match request {
        ReadRequest {
            messages: Some(messages),
            replace_key: None,
            group: None,
        } => {
            if messages.0.is_empty() || messages.is_too_long() {
                let message = format!("messages must have 1 to {MAX_MESSAGES} IDs");
                return Err(ApiError::invalid_request(message));
            }
            let ids = messages.0.iter().map(|id| id.parse::<MessageId>());
            let ids = ids.collect::<Result<_, _>>().map_err(|_| {
                ApiError::invalid_request("messages must have IDs such as those in `sous_push.id`")
            })?;
            Ok(WhatWasRead::Messages(ids))
        }
        ReadRequest {
            messages: None,
            replace_key: Some(key),
            group: None,
        } => {
            check_name("replace_key", &key, MAX_REPLACE_KEY_BYTES)?;
            Ok(WhatWasRead::Replacing {
                id: ReplaceId::of(&app.name, &key),
                counter: None,
            })
        }
        ReadRequest {
            messages: None,
            replace_key: None,
            group: Some(group),
        } => {
            if !app.is_on(Feature::Grouping) {
                let setting = Feature::Grouping.setting();
                return Err(ApiError::feature_off("grouping", &app.name, setting));
            }
            check_name("group", &group, MAX_GROUP_BYTES)?;
            Ok(WhatWasRead::Replacing {
                id: ReplaceId::of_group(&app.name, &group),
                counter: Some(counter_name(&group)),
            })
        }
        _ => Err(ApiError::invalid_request(
            "exactly one of messages, replace_key and group is needed",
        )),
    }
}

/// Records what a user read.
struct Reader {
    node: Node,
    device: Option<Box<str>>,
    sends_silent: bool,
}

impl Reader {
    async fn record(&self, report: &ReadReport) -> Result<ReadOutcome, StoreError> {
        let node = &self.node;
        let mut outcome = node.ask(node.store.mark_read(report)).await?;
        let to_clear = mem::take(&mut outcome.to_clear);
        if self.sends_silent
            && !to_clear.is_empty()
            && let Err(error) = self.send_silent(report, to_clear).await
        {
            // The report is stored, and the next notification clears the same.
            warn!(app = %report.app, %error, "a silent update to clear notifications was not sent");
        }
        Ok(outcome)
    }

    async fn send_silent(
        &self,
        report: &ReadReport,
        to_clear: Vec<ReplaceId>,
    ) -> Result<(), StoreError> {
        let node = &self.node;
        let content = clears::silent_update(to_clear);
        let devices = node.ask(node.store.devices(&report.app, &report.user));
        let mut recipients = Vec::new();
        for device in devices.await? {
            let is_other = Some(&device.id) != self.device.as_ref();
            let can_get = device.removed.is_none()
                && rich::is_supported(&content, Some(device.provider))
                && node.providers.get(&report.app, device.provider).is_ok();
            if is_other && can_get {
                recipients.push(Recipient {
                    user: device.user,
                    device: Some(device.id),
                });
            }
        }
        if recipients.is_empty() {
            return Ok(());
        }
        let id = MessageId::new();
        let message = Message {
            id,
            app: report.app.clone(),
            lane: Lane::Direct,
            urgency: Urgency::Normal,
            category: None,
            // The list has all of the last one, so a device that was away needs only the newest.
            replace_id: Some(ReplaceId::of_clears(&report.app)),
            expires_at: id.created_at() + millis(SILENT_LIFE),
            recipients,
            content,
            is_partial: false,
            story: Story::default(),
            traceparent: None,
            campaign: None,
            options: None,
            done: Positions::default(),
        };
        node.submit(vec![message], None).await.map(|_| ())
    }

    /// Repeats the report for messages that were on their way, as soon as they have arrived.
    async fn look_again(
        &self,
        mut report: ReadReport,
        mut held: BTreeSet<MessageId>,
        shutdown: &Shutdown,
    ) {
        for pause in PAUSES {
            tokio::select! {
                biased;
                () = shutdown.stop.cancelled() => return,
                () = sleep(pause) => {}
            }
            report.what = WhatWasRead::Held(held.clone());
            // A failure of the database may be over the next time.
            let recorded = tokio::select! {
                biased;
                () = shutdown.abort.cancelled() => return,
                outcome = self.record(&report) => outcome,
            };
            if let Ok(outcome) = recorded {
                held = outcome.held;
            }
            if held.is_empty() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::testing::TestApi,
        config::{ClearEverywhereConfig, Config, GroupingConfig},
        message::Address,
        model::Status,
        reason::Reason,
        store::{Finished, MessageSummary, Registration, Results},
        testing::{APP, apns, ended, fcm, message, user, web_push},
    };

    const PATH: &str = "/v1/apps/shop/users/ann/read";

    fn change_shop(config: &mut Config, change: impl FnOnce(&mut App)) {
        change(Arc::get_mut(config.apps.get_mut(APP).unwrap()).unwrap());
    }

    fn turn_on(config: &mut Config, silent_updates: bool) {
        change_shop(config, |app| {
            app.clear_everywhere = Some(ClearEverywhereConfig { silent_updates });
        });
    }

    /// A message that the phone of `ann` got.
    async fn delivered(api: &TestApi) -> Arc<Message> {
        let message = api.accept(message([user("ann")]), true).await;
        let results = Results {
            finished: vec![Finished {
                message: Arc::clone(&message),
                finished_at: now(),
                deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
            }],
            ..Results::default()
        };
        api.node.store.record_now(results).await.unwrap();
        message
    }

    async fn register(
        api: &TestApi,
        devices: impl IntoIterator<Item = (&'static str, &'static str, Address)>,
    ) {
        for (user, device, address) in devices {
            let registration = Registration {
                app: APP.into(),
                user: user.into(),
                device: device.into(),
                platform: address.provider().platforms()[0],
                address,
                language: None,
                time_zone: None,
                app_version: None,
                version_number: None,
                attributes: None,
                encryption: None,
                replaces: None,
                confirm_hash: None,
            };
            api.node.register(registration).await.unwrap();
        }
    }

    fn silent(messages: &[MessageSummary]) -> usize {
        let is_silent = |it: &&MessageSummary| it.status == Status::Sending;
        messages.iter().filter(is_silent).count()
    }

    #[tokio::test]
    async fn needs_exactly_one_way_to_name_what_was_read() {
        let api = TestApi::with(|config| turn_on(config, false)).await;
        let id = MessageId::new();
        let ids: Vec<_> = (0..101).map(|_| MessageId::new()).collect();
        for body in [
            json!({}),
            json!({ "messages": [] }),
            json!({ "messages": ids }),
            json!({ "messages": ["nothing"] }),
            json!({ "messages": [id], "replace_key": "order-1" }),
            json!({ "replace_key": "" }),
            json!({ "replace_key": "k".repeat(256) }),
            json!({ "replace_key": "a\0b" }),
            json!({ "everything": true }),
            json!([id]),
        ] {
            let answer = api.send_json("POST", PATH, &body).await;
            assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let long = format!(r#"{{"replace_key":"k"{}}}"#, " ".repeat(MAX_BODY_BYTES));
        let answer = api.send_json("POST", PATH, long).await;
        assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
        for body in [
            json!({ "messages": ids[..100] }),
            json!({ "replace_key": "order-1" }),
        ] {
            let answer = api.send_json("POST", PATH, &body).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        }
    }

    #[tokio::test]
    async fn a_group_needs_grouping() {
        let body = json!({ "group": "chat-12" });
        let off = TestApi::new().await.send_json("POST", PATH, &body).await;
        assert_eq!(
            (off.status, off.code()),
            (StatusCode::CONFLICT, "feature_off")
        );
        assert!(off.message().contains("apps.shop.grouping"));
        let api = TestApi::with(|config| {
            change_shop(config, |app| {
                app.grouping = Some(GroupingConfig {
                    window: Duration::from_secs(60),
                    text: Default::default(),
                });
            });
        })
        .await;
        let answer = api.send_json("POST", PATH, &body).await;
        assert_eq!(answer.body, json!({ "stopped": 0, "cleared": 0 }));
        let long = json!({ "group": "g".repeat(MAX_GROUP_BYTES + 1) });
        let answer = api.send_json("POST", PATH, long).await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn stops_what_waits_and_clears_only_when_the_feature_is_on() {
        for (is_on, cleared) in [(false, 0), (true, 1)] {
            let api = TestApi::with(|config| {
                if is_on {
                    turn_on(config, false);
                }
            })
            .await;
            let waits = api.accept(message([user("ann")]), false).await;
            let sent = delivered(&api).await;
            let body = json!({ "messages": [waits.id, sent.id] });
            let answer = api.send_json("POST", PATH, body).await;
            assert_eq!(answer.body, json!({ "stopped": 1, "cleared": cleared }));
            let messages = api.messages().await;
            assert_eq!(messages.len(), 2, "no silent update: {messages:?}");
            let why = api.node.store.why(&APP.into(), waits.id, "ann").await;
            let why = why.unwrap().unwrap();
            let reason = Some(Reason::AlreadyRead.into());
            assert_eq!(why.deliveries[0].reason, reason);
        }
    }

    #[tokio::test]
    async fn the_other_devices_get_one_silent_update() {
        let api = TestApi::with(|config| turn_on(config, true)).await;
        // The browser cannot get it, because each push to a browser has to show something.
        let devices = [
            ("ann", "phone", apns("aa")),
            ("ann", "tablet", fcm("bb")),
            ("ann", "browser", web_push("https://push.example/a")),
            ("ben", "phone", apns("cc")),
        ];
        register(&api, devices).await;
        let sent = delivered(&api).await;
        let body = json!({ "messages": [sent.id] });
        for _ in 0..2 {
            let answer = api.send_json("POST", PATH, &body).await;
            assert_eq!(answer.body, json!({ "stopped": 0, "cleared": 1 }));
            let messages = api.messages().await;
            assert_eq!((messages.len(), silent(&messages)), (2, 1));
            assert_eq!(messages[1].recipients, 2);
        }
    }

    #[tokio::test]
    async fn the_device_where_it_was_read_gets_none() {
        let client = |scope| Client {
            app: APP.into(),
            user: "ann".into(),
            device: Some("phone".into()),
            can_register: false,
            scopes: [scope].into(),
        };
        let body = json!({ "replace_key": "order-1" });
        let other = TestApi::for_client(client(ClientScope::Topics)).await;
        let answer = other.send_json("POST", CLIENT_READ, &body).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let api = TestApi::for_client(client(ClientScope::Read)).await;
        let answer = api.send_json("POST", CLIENT_READ, &body).await;
        assert_eq!(answer.body, json!({ "stopped": 0, "cleared": 0 }));

        let api = TestApi::new().await;
        let devices = ["phone", "tablet"].map(|device| ("ann", device, apns(device)));
        register(&api, devices).await;
        let reader = Reader {
            node: api.node.clone(),
            device: Some("phone".into()),
            sends_silent: true,
        };
        let sent = delivered(&api).await;
        let report = ReadReport {
            app: APP.into(),
            user: "ann".into(),
            what: WhatWasRead::Messages([sent.id].into()),
            at: now(),
            clears: true,
        };
        reader.record(&report).await.unwrap();
        let messages = api.messages().await;
        assert_eq!((messages.len(), messages[1].recipients), (2, 1));
    }

    #[tokio::test]
    async fn looks_again_at_a_message_on_its_way() {
        let api = TestApi::new().await;
        register(&api, [("ann", "phone", apns("aa"))]).await;
        let sent = api.accept(message([user("ann")]), true).await;
        let reader = Reader {
            node: api.node.clone(),
            device: None,
            sends_silent: true,
        };
        let report = ReadReport {
            app: APP.into(),
            user: "ann".into(),
            what: WhatWasRead::Messages([sent.id].into()),
            at: now(),
            clears: true,
        };
        let outcome = reader.record(&report).await.unwrap();
        assert_eq!(outcome.held, [sent.id].into());
        assert_eq!(api.messages().await.len(), 1);
        let results = Results {
            finished: vec![Finished {
                message: Arc::clone(&sent),
                finished_at: now(),
                deliveries: vec![ended("ann", "phone", Status::Accepted, None)],
            }],
            ..Results::default()
        };
        api.node.store.record_now(results).await.unwrap();
        reader
            .look_again(report, outcome.held, &Shutdown::default())
            .await;
        assert_eq!(api.messages().await.len(), 2);
    }

    #[tokio::test]
    async fn only_the_right_permission_can_report() {
        let api = TestApi::with_permissions([Permission::UsersRead]).await;
        let body = json!({ "replace_key": "order-1" });
        let answer = api.send_json("POST", PATH, &body).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let api = TestApi::with_permissions([Permission::UsersWrite]).await;
        let answer = api.send_json("POST", PATH, &body).await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_ne!(answer.body, Value::Null);
    }
}
