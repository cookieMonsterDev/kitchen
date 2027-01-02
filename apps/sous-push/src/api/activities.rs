//! Live Activities and broadcast channels endpoints (Phase 3C).

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    Api, CLIENT_ACTIVITY, CLIENT_ACTIVITY_START_TOKEN,
    admission::Caller,
    client_tokens::{Client, ClientScope},
    device_request::MAX_TOKEN_BYTES,
    error::ApiError,
    id::Names,
    message_request::{MAX_ID_BYTES, check_recipients},
    messages::{find_repeated, idempotency_key, sampled_trace, submit},
    preview,
    request::{Text, UnreadRequest, check_name, check_text},
};
use crate::{
    config::{App, Feature, Permission},
    message::{
        Activity, ActivityEvent, Content, Environment, Extras, MAX_LIFE, Message, Positions,
        Recipient,
    },
    model::{MessageId, Millis, Urgency, millis, now, timestamp},
    providers::ChannelError,
    store::{Accepted, ActivityChannel, IdempotencyKey},
    story::Story,
};

const MAX_ACTIVITY_NAME_BYTES: usize = 128;
const MAX_ACTIVITY_KIND_BYTES: usize = 128;
const MAX_SOUND_BYTES: usize = 128;
const MAX_DEVICES_WITHOUT_CHANNEL: u32 = 1_000;

/// Client token registration bodies carry only a hex token (and optional 128-byte kind).
const MAX_TOKEN_BODY_BYTES: usize = 8 * 1024;
/// Channel creation bodies carry only name, stores, and optional environment.
const MAX_CHANNEL_BODY_BYTES: usize = 4 * 1024;
/// Activity start/update/end bodies hold up to 1,000 recipients plus a <= 5 KiB APNs payload.
const MAX_ACTIVITY_BODY_BYTES: usize = 512 * 1024;
/// Upper bound on raw `attributes`/`state` JSON objects before cloning (APNs caps payloads at 5 KiB).
const MAX_ACTIVITY_JSON_BYTES: usize = 16 * 1024;

/// Live Activities run up to 8 hours and remain on the Lock Screen up to 4 more hours.
const UPDATE_TOKEN_TTL_MS: Millis = 12 * 3_600 * 1_000;
/// Push-to-start tokens persist across app sessions until refreshed or rejected.
const START_TOKEN_TTL_MS: Millis = 90 * 24 * 3_600 * 1_000;

const UNKNOWN_CHANNEL: &str = "there is no such activity channel";
const UNKNOWN_ACTIVITY: &str =
    "there is no active Live Activity or broadcast channel with this name";

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/activities", post(start))
        .route("/activities/preview", post(preview_start))
        .route("/activities/{name}/updates", post(update))
        .route("/activities/{name}/updates/preview", post(preview_update))
        .route("/activities/{name}/end", post(end))
        .route("/activities/{name}/end/preview", post(preview_end))
        .route(
            "/activity-channels",
            get(list_channels).post(create_channel),
        )
        .route("/activity-channels/{name}", delete(delete_channel))
}

pub fn client_routes() -> Router<Arc<Api>> {
    Router::new()
        .route(CLIENT_ACTIVITY_START_TOKEN, put(put_start_token))
        .route(
            CLIENT_ACTIVITY,
            put(put_activity_token).delete(delete_activity_token),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartTokenRequest<'a> {
    #[serde(borrow)]
    token: Text<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityTokenRequest<'a> {
    #[serde(borrow)]
    kind: Text<'a>,
    token: Text<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AlertRequest<'a> {
    #[serde(borrow)]
    title: Option<Text<'a>>,
    body: Option<Text<'a>>,
    sound: Option<Text<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartActivityRequest<'a> {
    #[serde(borrow)]
    to: &'a RawValue,
    kind: Text<'a>,
    name: Text<'a>,
    attributes: &'a RawValue,
    state: &'a RawValue,
    alert: Option<AlertRequest<'a>>,
    channel: Option<Text<'a>>,
    environment: Option<Environment>,
    stale_at: Option<Text<'a>>,
    urgency: Option<Text<'a>>,
    expires_in: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateActivityRequest<'a> {
    #[serde(borrow)]
    state: &'a RawValue,
    alert: Option<AlertRequest<'a>>,
    stale_at: Option<Text<'a>>,
    urgency: Option<Text<'a>>,
    expires_in: Option<u32>,
    environment: Option<Environment>,
    to: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndActivityRequest<'a> {
    #[serde(borrow)]
    state: &'a RawValue,
    alert: Option<AlertRequest<'a>>,
    stale_at: Option<Text<'a>>,
    dismiss_at: Option<Text<'a>>,
    urgency: Option<Text<'a>>,
    expires_in: Option<u32>,
    environment: Option<Environment>,
    to: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateChannelRequest<'a> {
    #[serde(borrow)]
    name: Text<'a>,
    stores: u8,
    environment: Option<Environment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelQuery {
    environment: Option<String>,
}

#[derive(Serialize)]
struct Sent {
    id: MessageId,
}

#[derive(Serialize)]
struct ChannelView<'a> {
    name: &'a str,
    environment: Environment,
    channel_id: &'a str,
    stores: u8,
    created_at: Timestamp,
}

impl<'a> From<&'a ActivityChannel> for ChannelView<'a> {
    fn from(channel: &'a ActivityChannel) -> Self {
        Self {
            name: &channel.name,
            environment: channel.environment,
            channel_id: &channel.channel_id,
            stores: channel.stores,
            created_at: timestamp(channel.created_at),
        }
    }
}

#[derive(Serialize)]
struct ChannelList<'a> {
    channels: Vec<ChannelView<'a>>,
}

fn require_live_activities(app: &App) -> Result<(), ApiError> {
    if !app.is_on(Feature::LiveActivities) {
        return Err(ApiError::feature_off(
            "live_activities",
            &app.name,
            Feature::LiveActivities.setting(),
        ));
    }
    Ok(())
}

fn check_client(client: &Client, device: &str) -> Result<(), ApiError> {
    if !client.can(ClientScope::Devices) {
        return Err(ApiError::forbidden("devices"));
    }
    if client.device.as_deref().is_some_and(|only| only != device) {
        return Err(ApiError::other_device());
    }
    check_text("the ID of the user", &client.user)?;
    check_name("the ID of the device", device, MAX_ID_BYTES)?;
    Ok(())
}

fn check_hex_token(text: &str) -> Result<Box<str>, ApiError> {
    let is_token = !text.is_empty()
        && text.len() <= MAX_TOKEN_BYTES
        && text.len().is_multiple_of(2)
        && text.bytes().all(|digit| digit.is_ascii_hexdigit());
    is_token
        .then(|| text.to_ascii_lowercase().into())
        .ok_or_else(|| {
            ApiError::invalid_request("token must be a non-empty hexadecimal string of even length")
        })
}

fn check_json_object(field: &str, raw: &RawValue) -> Result<Box<RawValue>, ApiError> {
    let text = raw.get();
    if text.as_bytes().contains(&0) {
        return Err(ApiError::invalid_request(format!(
            "{field} must not have U+0000"
        )));
    }
    // `raw` was already syntax-validated by `serde_json` during `body.parse()`, so checking the
    // leading byte verifies it is a JSON object without allocating a `serde_json::Value` DOM.
    if !text.trim_start().starts_with('{') {
        return Err(ApiError::invalid_request(format!(
            "{field} must be a JSON object"
        )));
    }
    if text.len() > MAX_ACTIVITY_JSON_BYTES {
        return Err(ApiError::body_too_large(MAX_ACTIVITY_JSON_BYTES));
    }
    Ok(raw.to_owned())
}

fn check_timestamp(field: &str, text: Option<&str>) -> Result<Option<Millis>, ApiError> {
    let Some(text) = text else {
        return Ok(None);
    };
    let parsed: Timestamp = text.parse().map_err(|_| {
        ApiError::invalid_request(format!(
            "{field} must be a time such as 2026-12-29T10:00:00Z"
        ))
    })?;
    Ok(Some(parsed.as_millisecond()))
}

fn check_urgency(text: Option<&str>) -> Result<Urgency, ApiError> {
    match text {
        Some(name) => name.parse().map_err(|_| {
            ApiError::must_be_one_of("urgency", Urgency::ALL.iter().map(|known| known.name()))
        }),
        None => Ok(Urgency::Normal),
    }
}

fn check_lifetime(app: &App, expires_in: Option<u32>) -> Result<Millis, ApiError> {
    let lifetime = expires_in.map_or(app.default_expiry, |seconds| {
        Duration::from_secs(seconds.into())
    });
    if lifetime > MAX_LIFE {
        let longest = MAX_LIFE.as_secs();
        return Err(ApiError::invalid_request(format!(
            "expires_in must be from 0 to {longest} seconds"
        )));
    }
    Ok(millis(lifetime))
}

struct CheckedAlert {
    title: Option<Box<str>>,
    text: Option<Box<str>>,
    sound: Option<Box<str>>,
}

fn check_alert(alert: Option<AlertRequest<'_>>) -> Result<CheckedAlert, ApiError> {
    let Some(alert) = alert else {
        return Ok(CheckedAlert {
            title: None,
            text: None,
            sound: None,
        });
    };
    if let Some(title) = &alert.title {
        check_text("alert.title", title)?;
    }
    if let Some(body) = &alert.body {
        check_text("alert.body", body)?;
    }
    if let Some(sound) = &alert.sound {
        check_name("alert.sound", sound, MAX_SOUND_BYTES)?;
    }
    Ok(CheckedAlert {
        title: alert.title.map(Into::into),
        text: alert.body.map(Into::into),
        sound: alert.sound.map(Into::into),
    })
}

fn parse_environment_query(value: Option<&str>) -> Result<Option<Environment>, ApiError> {
    match value {
        None => Ok(None),
        Some("production") => Ok(Some(Environment::Production)),
        Some("sandbox") => Ok(Some(Environment::Sandbox)),
        Some(_) => Err(ApiError::must_be_one_of(
            "environment",
            ["production", "sandbox"].into_iter(),
        )),
    }
}

fn map_channel_error(error: ChannelError) -> ApiError {
    match error {
        ChannelError::CredentialsRefused => ApiError::credentials_refused(
            "Apple refused the APNs credentials for broadcast channels",
        ),
        ChannelError::TopicRefused => {
            ApiError::credentials_refused("Apple refused the bundle ID for broadcast channels")
        }
        ChannelError::FeatureNotEnabled => ApiError::credentials_refused(
            "broadcast push notifications are not enabled for this bundle ID in Apple Developer",
        ),
        ChannelError::LimitReached => ApiError::invalid_request(
            "Apple's limit of 10,000 broadcast channels for this app was reached",
        ),
        ChannelError::Unavailable => {
            ApiError::unavailable("Apple's broadcast channel service is unavailable")
        }
    }
}

/// `PUT /v1/client/devices/{device}/activity-start-tokens/{kind}`
async fn put_start_token(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names((device, kind)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<StatusCode, ApiError> {
    check_client(&client, &device)?;
    let app = api.app(&client.app)?;
    require_live_activities(app)?;
    check_name("kind", &kind, MAX_ACTIVITY_KIND_BYTES)?;
    let body = request.read(MAX_TOKEN_BODY_BYTES).await?;
    let req: StartTokenRequest = body.parse()?;
    let token = check_hex_token(&req.token)?;
    drop(body);
    let expires_at = now() + START_TOKEN_TTL_MS;
    api.node
        .ask(api.node.store.put_activity_token(
            &app.name,
            &client.user,
            &device,
            &kind,
            "",
            &token,
            expires_at,
        ))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /v1/client/devices/{device}/activities/{name}`
async fn put_activity_token(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names((device, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<StatusCode, ApiError> {
    check_client(&client, &device)?;
    let app = api.app(&client.app)?;
    require_live_activities(app)?;
    check_name("name", &name, MAX_ACTIVITY_NAME_BYTES)?;
    let body = request.read(MAX_TOKEN_BODY_BYTES).await?;
    let req: ActivityTokenRequest = body.parse()?;
    check_name("kind", &req.kind, MAX_ACTIVITY_KIND_BYTES)?;
    let token = check_hex_token(&req.token)?;
    let kind: Box<str> = req.kind.into();
    drop(body);
    let expires_at = now() + UPDATE_TOKEN_TTL_MS;
    api.node
        .ask(api.node.store.put_activity_token(
            &app.name,
            &client.user,
            &device,
            &kind,
            &name,
            &token,
            expires_at,
        ))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/client/devices/{device}/activities/{name}`
async fn delete_activity_token(
    State(api): State<Arc<Api>>,
    Extension(client): Extension<Client>,
    Names((device, name)): Names<(String, String)>,
) -> Result<StatusCode, ApiError> {
    check_client(&client, &device)?;
    let app = api.app(&client.app)?;
    require_live_activities(app)?;
    check_name("name", &name, MAX_ACTIVITY_NAME_BYTES)?;
    api.node
        .ask(
            api.node
                .store
                .delete_activity_token(&app.name, &client.user, &device, &name),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

struct ParsedStart {
    recipients: Vec<Recipient>,
    kind: Box<str>,
    name: Box<str>,
    attributes: Box<RawValue>,
    state: Box<RawValue>,
    alert: CheckedAlert,
    stale_at: Option<Millis>,
    urgency: Urgency,
    lifetime: Millis,
    channel_name: Option<Box<str>>,
    environment: Option<Environment>,
}

fn parse_start(app: &App, body: &super::request::ReadBody) -> Result<ParsedStart, ApiError> {
    let req: StartActivityRequest = body.parse()?;
    let recipients = check_recipients(req.to)?;
    check_name("kind", &req.kind, MAX_ACTIVITY_KIND_BYTES)?;
    check_name("name", &req.name, MAX_ACTIVITY_NAME_BYTES)?;
    let attributes = check_json_object("attributes", req.attributes)?;
    let state = check_json_object("state", req.state)?;
    let alert = check_alert(req.alert)?;
    let stale_at = check_timestamp("stale_at", req.stale_at.as_deref())?;
    let urgency = check_urgency(req.urgency.as_deref())?;
    let lifetime = check_lifetime(app, req.expires_in)?;
    let channel_name = match &req.channel {
        Some(name) => {
            check_name("channel", name, MAX_ACTIVITY_NAME_BYTES)?;
            Some(Box::<str>::from(&**name))
        }
        None => None,
    };
    Ok(ParsedStart {
        recipients,
        kind: req.kind.into(),
        name: req.name.into(),
        attributes,
        state,
        alert,
        stale_at,
        urgency,
        lifetime,
        channel_name,
        environment: req.environment,
    })
}

async fn build_start_message(
    api: &Api,
    app: &App,
    parsed: ParsedStart,
    trace: Option<String>,
) -> Result<Message, ApiError> {
    let ParsedStart {
        recipients,
        kind,
        name,
        attributes,
        state,
        alert: CheckedAlert { title, text, sound },
        stale_at,
        urgency,
        lifetime,
        channel_name,
        environment,
    } = parsed;

    let channel_id = if let Some(channel_name) = channel_name {
        let found = match environment {
            Some(env) => {
                api.node
                    .ask(
                        api.node
                            .store
                            .get_activity_channel(&app.name, &channel_name, env),
                    )
                    .await?
            }
            None => api
                .node
                .ask(
                    api.node
                        .store
                        .activity_channels_by_name(&app.name, &channel_name),
                )
                .await?
                .into_iter()
                .next(),
        };
        let channel = found.ok_or_else(|| ApiError::not_found(UNKNOWN_CHANNEL))?;
        Some(channel.channel_id)
    } else {
        None
    };

    let id = MessageId::new();
    let message = Message {
        id,
        app: app.name.clone(),
        lane: urgency.lane(),
        urgency,
        category: None,
        replace_id: None,
        expires_at: id.created_at() + lifetime,
        recipients,
        content: Content {
            title,
            subtitle: None,
            text,
            data: None,
            link: None,
            extras: Some(Box::new(Extras {
                sound,
                activity: Some(Activity {
                    event: ActivityEvent::Start,
                    kind,
                    name,
                    channel: channel_id,
                    stores: None,
                    attributes: Some(attributes),
                    state,
                    stale_at,
                    dismiss_at: None,
                }),
                ..Extras::default()
            })),
        },
        is_partial: false,
        story: Story::default(),
        traceparent: trace.map(Into::into),
        campaign: None,
        options: None,
        done: Positions::default(),
    };
    api.node
        .providers
        .check_size(&message)
        .map_err(ApiError::payload_too_large)?;
    Ok(message)
}

struct ParsedUpdateOrEnd {
    event: ActivityEvent,
    state: Box<RawValue>,
    alert: CheckedAlert,
    stale_at: Option<Millis>,
    dismiss_at: Option<Millis>,
    urgency: Urgency,
    lifetime: Millis,
    environment: Option<Environment>,
    explicit_recipients: Option<Vec<Recipient>>,
}

#[allow(clippy::too_many_arguments)]
fn parse_update_or_end(
    app: &App,
    name: &str,
    event: ActivityEvent,
    state_raw: &RawValue,
    alert: Option<AlertRequest<'_>>,
    stale_at: Option<&str>,
    dismiss_at: Option<&str>,
    urgency: Option<&str>,
    expires_in: Option<u32>,
    environment: Option<Environment>,
    to: Option<&RawValue>,
) -> Result<ParsedUpdateOrEnd, ApiError> {
    check_name("name", name, MAX_ACTIVITY_NAME_BYTES)?;
    Ok(ParsedUpdateOrEnd {
        event,
        state: check_json_object("state", state_raw)?,
        alert: check_alert(alert)?,
        stale_at: check_timestamp("stale_at", stale_at)?,
        dismiss_at: check_timestamp("dismiss_at", dismiss_at)?,
        urgency: check_urgency(urgency)?,
        lifetime: check_lifetime(app, expires_in)?,
        environment,
        explicit_recipients: to.map(check_recipients).transpose()?,
    })
}

async fn build_update_or_end_message(
    api: &Api,
    app: &App,
    name: &str,
    parsed: ParsedUpdateOrEnd,
    trace: Option<String>,
) -> Result<Message, ApiError> {
    let ParsedUpdateOrEnd {
        event,
        state,
        alert: CheckedAlert { title, text, sound },
        stale_at,
        dismiss_at,
        urgency,
        lifetime,
        environment,
        explicit_recipients,
    } = parsed;

    let (recipients, channel_id, stores) = if let Some(recipients) = explicit_recipients {
        (recipients, None, None)
    } else {
        let channels = api
            .node
            .ask(api.node.store.activity_channels_by_name(&app.name, name))
            .await?;
        let matched_channel = match environment {
            Some(env) => channels.into_iter().find(|ch| ch.environment == env),
            None => channels.into_iter().next(),
        };
        if let Some(channel) = matched_channel {
            // Broadcast channel recipient: `["", "<channel>"]`.
            let recipient = Recipient {
                user: "".into(),
                device: Some(name.into()),
            };
            (
                vec![recipient],
                Some(channel.channel_id),
                Some(channel.stores),
            )
        } else if environment.is_some() {
            return Err(ApiError::not_found(UNKNOWN_CHANNEL));
        } else {
            let devices = api
                .node
                .ask(api.node.store.activity_devices_by_name(
                    &app.name,
                    name,
                    now(),
                    MAX_DEVICES_WITHOUT_CHANNEL + 1,
                ))
                .await?;
            if devices.len() > MAX_DEVICES_WITHOUT_CHANNEL as usize {
                return Err(ApiError::too_many_recipients(
                    "this Live Activity has more than 1,000 devices; use a broadcast channel \
                     instead",
                ));
            }
            if devices.is_empty() {
                return Err(ApiError::not_found(UNKNOWN_ACTIVITY));
            }
            let mut recipients: Vec<Recipient> = devices
                .into_iter()
                .map(|device| Recipient {
                    user: device.user,
                    device: Some(device.device),
                })
                .collect();
            recipients.sort_unstable();
            recipients.dedup();
            (recipients, None, None)
        }
    };

    let id = MessageId::new();
    let message = Message {
        id,
        app: app.name.clone(),
        lane: urgency.lane(),
        urgency,
        category: None,
        replace_id: None,
        expires_at: id.created_at() + lifetime,
        recipients,
        content: Content {
            title,
            subtitle: None,
            text,
            data: None,
            link: None,
            extras: Some(Box::new(Extras {
                sound,
                activity: Some(Activity {
                    event,
                    kind: "".into(),
                    name: name.into(),
                    channel: channel_id,
                    stores,
                    attributes: None,
                    state,
                    stale_at,
                    dismiss_at,
                }),
                ..Extras::default()
            })),
        },
        is_partial: false,
        story: Story::default(),
        traceparent: trace.map(Into::into),
        campaign: None,
        options: None,
        done: Positions::default(),
    };
    api.node
        .providers
        .check_size(&message)
        .map_err(ApiError::payload_too_large)?;
    Ok(message)
}

async fn submit_one(
    api: &Api,
    caller: &Caller,
    message: Message,
    key: Option<IdempotencyKey>,
) -> Result<Response, ApiError> {
    let id = message.id;
    let messages = vec![message];
    let accepted = match api.admission.count(caller, &messages) {
        Ok(counted) => submit(api, caller, messages, key, counted).await?,
        Err(refused) => find_repeated(api, key.as_ref()).await.ok_or(refused)?,
    };
    match accepted {
        Accepted::Stored => Ok((StatusCode::ACCEPTED, Json(Sent { id })).into_response()),
        Accepted::Repeated { first, .. } => {
            Ok((StatusCode::OK, Json(Sent { id: first })).into_response())
        }
        Accepted::Conflict => Err(ApiError::idempotency_conflict()),
    }
}

/// `POST /v1/apps/{app}/activities`
async fn start(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let key = idempotency_key(&request.headers)?;
    let trace = sampled_trace(&request.headers);
    let body = request.read(MAX_ACTIVITY_BODY_BYTES).await?;
    let key = key.map(|key| IdempotencyKey::new(&app.name, &key, "/activities", &body));
    let parsed = parse_start(app, &body)?;
    drop(body);
    let message = build_start_message(&api, app, parsed, trace).await?;
    submit_one(&api, &caller, message, key).await
}

/// `POST /v1/apps/{app}/activities/preview`
async fn preview_start(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let body = request.read(MAX_ACTIVITY_BODY_BYTES).await?;
    let parsed = parse_start(app, &body)?;
    drop(body);
    let message = build_start_message(&api, app, parsed, None).await?;
    let result = api.node.preview(&message, preview::MAX_DEVICES).await?;
    Ok(Json(preview::view(&result)).into_response())
}

/// `POST /v1/apps/{app}/activities/{name}/updates`
async fn update(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let key = idempotency_key(&request.headers)?;
    let trace = sampled_trace(&request.headers);
    let body = request.read(MAX_ACTIVITY_BODY_BYTES).await?;
    let path = format!("/activities/{name}/updates");
    let key = key.map(|key| IdempotencyKey::new(&app.name, &key, &path, &body));
    let req: UpdateActivityRequest = body.parse()?;
    let parsed = parse_update_or_end(
        app,
        &name,
        ActivityEvent::Update,
        req.state,
        req.alert,
        req.stale_at.as_deref(),
        None,
        req.urgency.as_deref(),
        req.expires_in,
        req.environment,
        req.to,
    )?;
    drop(body);
    let message = build_update_or_end_message(&api, app, &name, parsed, trace).await?;
    submit_one(&api, &caller, message, key).await
}

/// `POST /v1/apps/{app}/activities/{name}/updates/preview`
async fn preview_update(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let body = request.read(MAX_ACTIVITY_BODY_BYTES).await?;
    let req: UpdateActivityRequest = body.parse()?;
    let parsed = parse_update_or_end(
        app,
        &name,
        ActivityEvent::Update,
        req.state,
        req.alert,
        req.stale_at.as_deref(),
        None,
        req.urgency.as_deref(),
        req.expires_in,
        req.environment,
        req.to,
    )?;
    drop(body);
    let message = build_update_or_end_message(&api, app, &name, parsed, None).await?;
    let result = api.node.preview(&message, preview::MAX_DEVICES).await?;
    Ok(Json(preview::view(&result)).into_response())
}

/// `POST /v1/apps/{app}/activities/{name}/end`
async fn end(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let key = idempotency_key(&request.headers)?;
    let trace = sampled_trace(&request.headers);
    let body = request.read(MAX_ACTIVITY_BODY_BYTES).await?;
    let path = format!("/activities/{name}/end");
    let key = key.map(|key| IdempotencyKey::new(&app.name, &key, &path, &body));
    let req: EndActivityRequest = body.parse()?;
    let parsed = parse_update_or_end(
        app,
        &name,
        ActivityEvent::End,
        req.state,
        req.alert,
        req.stale_at.as_deref(),
        req.dismiss_at.as_deref(),
        req.urgency.as_deref(),
        req.expires_in,
        req.environment,
        req.to,
    )?;
    drop(body);
    let message = build_update_or_end_message(&api, app, &name, parsed, trace).await?;
    submit_one(&api, &caller, message, key).await
}

/// `POST /v1/apps/{app}/activities/{name}/end/preview`
async fn preview_end(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::MessagesSend)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let body = request.read(MAX_ACTIVITY_BODY_BYTES).await?;
    let req: EndActivityRequest = body.parse()?;
    let parsed = parse_update_or_end(
        app,
        &name,
        ActivityEvent::End,
        req.state,
        req.alert,
        req.stale_at.as_deref(),
        req.dismiss_at.as_deref(),
        req.urgency.as_deref(),
        req.expires_in,
        req.environment,
        req.to,
    )?;
    drop(body);
    let message = build_update_or_end_message(&api, app, &name, parsed, None).await?;
    let result = api.node.preview(&message, preview::MAX_DEVICES).await?;
    Ok(Json(preview::view(&result)).into_response())
}

/// `GET /v1/apps/{app}/activity-channels`
async fn list_channels(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentRead)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let channels = api
        .node
        .ask(api.node.store.list_activity_channels(&app.name))
        .await?;
    let list = ChannelList {
        channels: channels.iter().map(ChannelView::from).collect(),
    };
    Ok(Json(list).into_response())
}

/// `POST /v1/apps/{app}/activity-channels`
async fn create_channel(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::ContentWrite)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let apns = app
        .apns
        .as_ref()
        .ok_or_else(|| ApiError::feature_off("apns", &app.name, "apns"))?;
    let body = request.read(MAX_CHANNEL_BODY_BYTES).await?;
    let req: CreateChannelRequest = body.parse()?;
    check_name("name", &req.name, MAX_ACTIVITY_NAME_BYTES)?;
    if req.stores > 1 {
        return Err(ApiError::invalid_request("stores must be 0 or 1"));
    }
    let name: Box<str> = req.name.into();
    let stores = req.stores;
    let environment = req.environment.unwrap_or(Environment::Production);
    drop(body);

    if api
        .node
        .ask(
            api.node
                .store
                .get_activity_channel(&app.name, &name, environment),
        )
        .await?
        .is_some()
    {
        return Err(ApiError::channel_exists());
    }

    let channel_id = api
        .node
        .providers
        .create_activity_channel(apns, environment, stores)
        .await
        .map_err(map_channel_error)?;

    let channel = ActivityChannel {
        name,
        environment,
        channel_id,
        stores,
        created_at: now(),
    };
    let inserted = api
        .node
        .ask(api.node.store.create_activity_channel(&app.name, &channel))
        .await?;
    if !inserted {
        // Race with another concurrent create: clean up the duplicate channel at Apple.
        let _ = api
            .node
            .providers
            .delete_activity_channel(apns, environment, &channel.channel_id)
            .await;
        return Err(ApiError::channel_exists());
    }
    Ok((StatusCode::CREATED, Json(ChannelView::from(&channel))).into_response())
}

/// `DELETE /v1/apps/{app}/activity-channels/{name}`
async fn delete_channel(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, name)): Names<(String, String)>,
    query: Result<Query<ChannelQuery>, QueryRejection>,
) -> Result<StatusCode, ApiError> {
    caller.require(&app, Permission::ContentWrite)?;
    let app = api.app(&app)?;
    require_live_activities(app)?;
    let apns = app
        .apns
        .as_ref()
        .ok_or_else(|| ApiError::feature_off("apns", &app.name, "apns"))?;
    check_name("name", &name, MAX_ACTIVITY_NAME_BYTES)?;
    let Query(query) = query?;
    let environment = parse_environment_query(query.environment.as_deref())?;

    let channels = match environment {
        Some(env) => api
            .node
            .ask(api.node.store.get_activity_channel(&app.name, &name, env))
            .await?
            .into_iter()
            .collect::<Vec<_>>(),
        None => {
            api.node
                .ask(api.node.store.activity_channels_by_name(&app.name, &name))
                .await?
        }
    };
    if channels.is_empty() {
        return Err(ApiError::not_found(UNKNOWN_CHANNEL));
    }
    for channel in &channels {
        api.node
            .providers
            .delete_activity_channel(apns, channel.environment, &channel.channel_id)
            .await
            .map_err(map_channel_error)?;
        api.node
            .ask(api.node.store.delete_activity_channel(
                &app.name,
                &channel.name,
                channel.environment,
            ))
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        api::testing::TestApi, config::LiveActivitiesConfig, model::AppName, testing::APP,
    };

    async fn api_with_live_activities() -> TestApi {
        TestApi::with(|config| {
            let app = App {
                live_activities: Some(LiveActivitiesConfig {}),
                ..App::for_tests(APP)
            };
            config.apps.insert(AppName::from(APP), Arc::new(app));
        })
        .await
    }

    #[tokio::test]
    async fn all_endpoints_return_409_feature_off_when_disabled() {
        let api = TestApi::new().await;
        for (method, path, body) in [
            (
                "POST",
                "/v1/apps/shop/activities",
                json!({
                    "to": { "user": "ann" },
                    "kind": "Delivery",
                    "name": "order-1",
                    "attributes": {},
                    "state": { "step": 1 }
                }),
            ),
            (
                "POST",
                "/v1/apps/shop/activities/order-1/updates",
                json!({ "state": { "step": 2 } }),
            ),
            (
                "POST",
                "/v1/apps/shop/activities/order-1/end",
                json!({ "state": { "step": 3 } }),
            ),
            ("GET", "/v1/apps/shop/activity-channels", json!({})),
            (
                "POST",
                "/v1/apps/shop/activity-channels",
                json!({ "name": "game-1", "stores": 0 }),
            ),
            (
                "DELETE",
                "/v1/apps/shop/activity-channels/game-1",
                json!({}),
            ),
        ] {
            let answer = if method == "GET" || method == "DELETE" {
                api.call(method, path).await
            } else {
                api.send_json(method, path, body).await
            };
            assert_eq!(answer.status, StatusCode::CONFLICT, "{method} {path}");
            assert_eq!(answer.code(), "feature_off", "{method} {path}");
            assert!(
                answer.message().contains("apps.shop.live_activities"),
                "{method} {path}: {}",
                answer.message()
            );
        }

        let client = Client {
            app: APP.into(),
            user: "ann".into(),
            device: Some("phone".into()),
            can_register: true,
            scopes: [ClientScope::Devices].into(),
        };
        let client_api = TestApi::for_client(client).await;
        for (method, path, body) in [
            (
                "PUT",
                "/v1/client/devices/phone/activity-start-tokens/Delivery",
                json!({ "token": "aabbcc" }),
            ),
            (
                "PUT",
                "/v1/client/devices/phone/activities/order-1",
                json!({ "kind": "Delivery", "token": "ddeeff" }),
            ),
            (
                "DELETE",
                "/v1/client/devices/phone/activities/order-1",
                json!({}),
            ),
        ] {
            let answer = if method == "DELETE" {
                client_api.call(method, path).await
            } else {
                client_api.send_json(method, path, body).await
            };
            assert_eq!(answer.status, StatusCode::CONFLICT, "{method} {path}");
            assert_eq!(answer.code(), "feature_off", "{method} {path}");
            assert!(answer.message().contains("apps.shop.live_activities"));
        }
    }

    #[tokio::test]
    async fn validates_start_update_end_and_rejects_over_1000_devices_without_channel() {
        let api = api_with_live_activities().await;
        let app = AppName::from(APP);

        // Missing channel on start -> 404.
        let missing_channel = api
            .send_json(
                "POST",
                "/v1/apps/shop/activities",
                json!({
                    "to": { "user": "ann" },
                    "kind": "Delivery",
                    "name": "order-1",
                    "attributes": {},
                    "state": { "step": 1 },
                    "channel": "no-such-channel"
                }),
            )
            .await;
        assert_eq!(missing_channel.status, StatusCode::NOT_FOUND);

        // Invalid stores value -> 422.
        let bad_stores = api
            .send_json(
                "POST",
                "/v1/apps/shop/activity-channels",
                json!({ "name": "game-1", "stores": 2 }),
            )
            .await;
        assert_eq!(bad_stores.status, StatusCode::UNPROCESSABLE_ENTITY);

        // More than 1,000 devices registered for one activity name -> 422 telling to use a channel.
        let future = now() + 3_600_000;
        for i in 0..=1_000 {
            api.node
                .store
                .put_activity_token(
                    &app,
                    &format!("u{i}"),
                    "phone",
                    "Match",
                    "big-game",
                    "aabb",
                    future,
                )
                .await
                .unwrap();
        }
        let too_many = api
            .send_json(
                "POST",
                "/v1/apps/shop/activities/big-game/updates",
                json!({ "state": { "score": "1-0" } }),
            )
            .await;
        assert_eq!(too_many.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(too_many.code(), "too_many_recipients");
        assert!(too_many.message().contains("broadcast channel"));

        // Client Live Activity token endpoints cap request bodies at 8 KiB.
        let client = Client {
            app: APP.into(),
            user: "ann".into(),
            device: Some("phone".into()),
            can_register: true,
            scopes: [ClientScope::Devices].into(),
        };
        let client_api = TestApi::for_client_with(client, |config| {
            let app = App {
                live_activities: Some(LiveActivitiesConfig {}),
                ..App::for_tests(APP)
            };
            config.apps.insert(AppName::from(APP), Arc::new(app));
        })
        .await;
        let big = format!(r#"{{"token":"{}"}}"#, "aa".repeat(MAX_TOKEN_BODY_BYTES));
        for path in [
            "/v1/client/devices/phone/activity-start-tokens/Delivery",
            "/v1/client/devices/phone/activities/order-1",
        ] {
            let answer = client_api.send_json("PUT", path, &big).await;
            assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
            assert_eq!(answer.code(), "body_too_large");
        }
    }
}
