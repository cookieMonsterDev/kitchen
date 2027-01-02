//! Campaigns: starting, previewing, reading and stopping them.

use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    Api,
    admission::Caller,
    audience_request::{ParsedAudience, parse_audience},
    error::ApiError,
    id::{Names, parse},
    lists::{cursor, page_after_id},
    message_request::{
        ActionRequest, CheckedFields, MAX_ACTIONS, MAX_BODY_BYTES, MAX_ID_BYTES, SharedFields,
        TemplateRequest,
    },
    messages::idempotency_key,
    preview::{AssumptionView, CountsView, PayloadView},
    request::{List, ReadBody, Text, UnreadRequest, check_name},
    times::Schedule,
};
use crate::{
    campaigns::{
        BatchContent, CampaignSchedule, Part, parts_of,
        view::CampaignView,
        why::{CampaignWhy, CampaignWhyView},
    },
    config::{App, Feature, Permission},
    dispatch::{CampaignPartPreview, CampaignPlan, CampaignPreview},
    message::InCampaign,
    model::{
        CampaignId, CampaignStatus, Lane, MessageId, Millis, ProviderKind, millis, now, timestamp,
    },
    rules::AppRules,
    store::{Audience, CampaignChange, CreatedCampaign, IdempotencyKey, NewCampaign},
};

const MAX_NAME_BYTES: usize = 128;

/// How long a preview may count the audience.
const PREVIEW_BUDGET: Duration = Duration::from_secs(5);

/// The name of the list, for its cursors.
const CAMPAIGNS: &str = "campaigns";

const UNKNOWN_CAMPAIGN: &str = "there is no such campaign, or its records were deleted";

/// The body of `POST /campaigns` and of its preview.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignRequest<'a> {
    #[serde(borrow)]
    name: Option<Text<'a>>,
    #[serde(borrow)]
    audience: &'a RawValue,
    title: Option<Text<'a>>,
    subtitle: Option<Text<'a>>,
    text: Option<Text<'a>>,
    data: Option<&'a RawValue>,
    link: Option<Text<'a>>,
    category: Option<Text<'a>>,
    urgency: Option<Text<'a>>,
    replace_key: Option<Text<'a>>,
    speed: Option<u32>,
    expires_in: Option<u32>,
    send_at: Option<Text<'a>>,
    send_at_local: Option<Text<'a>>,
    template: Option<TemplateRequest<'a>>,
    image: Option<Text<'a>>,
    actions: Option<List<ActionRequest<'a>, MAX_ACTIONS>>,
    sound: Option<Text<'a>>,
    badge: Option<u32>,
    silent: Option<bool>,
    // These are only for messages. They are here for an error that says so.
    group: Option<Text<'a>>,
    only_when_needed: Option<bool>,
    fallback_after: Option<u32>,
    sealed: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    status: Option<String>,
    limit: Option<String>,
    cursor: Option<String>,
}

#[derive(Serialize)]
struct CreatedView {
    id: CampaignId,
}

#[derive(Serialize)]
struct CampaignListView<'a> {
    campaigns: Vec<CampaignView<'a>>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct CampaignPreviewView<'a> {
    counts: CountsView,
    payloads: Vec<PayloadView<'a>>,
    parts: Vec<PartPreviewView>,
    assumptions: Vec<AssumptionView>,
    is_complete: bool,
}

#[derive(Serialize)]
struct PartPreviewView {
    provider: ProviderKind,
    starts_at: Timestamp,
    devices: u64,
}

impl From<&CampaignPartPreview> for PartPreviewView {
    fn from(part: &CampaignPartPreview) -> Self {
        Self {
            provider: part.provider,
            starts_at: timestamp(part.starts_at),
            devices: part.devices,
        }
    }
}

impl<'a> From<&'a CampaignPreview> for CampaignPreviewView<'a> {
    fn from(preview: &'a CampaignPreview) -> Self {
        Self {
            counts: (&preview.counts).into(),
            payloads: preview.payloads.iter().map(Into::into).collect(),
            parts: preview.parts.iter().map(Into::into).collect(),
            assumptions: preview.assumptions.iter().map(Into::into).collect(),
            is_complete: preview.is_complete,
        }
    }
}

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/campaigns", get(list).post(create))
        .route("/campaigns/preview", post(preview))
        .route("/campaigns/{id}", get(read))
        .route("/campaigns/{id}/users/{user}", get(why))
        .route("/campaigns/{id}/pause", post(pause))
        .route("/campaigns/{id}/resume", post(resume))
        .route("/campaigns/{id}/cancel", post(cancel))
}

struct CheckedCampaign {
    name: Option<Box<str>>,
    audience: Audience,
    send: BatchContent,
    speed: Option<u32>,
    schedule: Schedule,
    parts: Vec<Part>,
}

/// Owned fields extracted when a template lookup must happen after dropping [`ReadBody`].
struct PendingTemplateCampaign {
    name: Option<Box<str>>,
    audience: ParsedAudience,
    speed: Option<u32>,
    title: Option<Text<'static>>,
    subtitle: Option<Text<'static>>,
    text: Option<Text<'static>>,
    data: Option<Box<RawValue>>,
    link: Option<Text<'static>>,
    category: Option<Text<'static>>,
    urgency: Option<Text<'static>>,
    replace_key: Option<Text<'static>>,
    expires_in: Option<u32>,
    send_at: Option<Text<'static>>,
    send_at_local: Option<Text<'static>>,
    template_name: Text<'static>,
    template_variables: Option<Box<RawValue>>,
    image: Option<Text<'static>>,
    actions: Option<List<ActionRequest<'static>, MAX_ACTIONS>>,
    sound: Option<Text<'static>>,
    badge: Option<u32>,
    silent: Option<bool>,
    sealed: Option<Box<RawValue>>,
}

/// Parsed campaign ready to resolve against the database without holding `ReadBody`.
enum ParsedCampaign {
    Checked {
        name: Option<Box<str>>,
        audience: ParsedAudience,
        send: Box<BatchContent>,
        speed: Option<u32>,
        schedule: Schedule,
        parts: Vec<Part>,
    },
    NeedsTemplate(Box<PendingTemplateCampaign>),
}

fn parse_campaign(
    api: &Api,
    app: &App,
    body: &ReadBody,
    now: Millis,
) -> Result<ParsedCampaign, ApiError> {
    let request: CampaignRequest = body.parse()?;
    for (field, is_set) in [
        ("group", request.group.is_some()),
        ("only_when_needed", request.only_when_needed.is_some()),
        ("fallback_after", request.fallback_after.is_some()),
    ] {
        if is_set {
            let message = format!("{field} is only for messages, and not for campaigns");
            return Err(ApiError::invalid_request(message));
        }
    }
    if let Some(name) = &request.name {
        check_name("name", name, MAX_NAME_BYTES)?;
    }
    if request.speed == Some(0) {
        return Err(ApiError::invalid_request("speed must be at least 1"));
    }
    let audience = parse_audience(request.audience)?;

    if app.is_on(Feature::Templates)
        && let Some(template) = request.template
    {
        return Ok(ParsedCampaign::NeedsTemplate(Box::new(
            PendingTemplateCampaign {
                name: request.name.map(Into::into),
                audience,
                speed: request.speed,
                title: request.title.map(Text::into_owned),
                subtitle: request.subtitle.map(Text::into_owned),
                text: request.text.map(Text::into_owned),
                data: request.data.map(ToOwned::to_owned),
                link: request.link.map(Text::into_owned),
                category: request.category.map(Text::into_owned),
                urgency: request.urgency.map(Text::into_owned),
                replace_key: request.replace_key.map(Text::into_owned),
                expires_in: request.expires_in,
                send_at: request.send_at.map(Text::into_owned),
                send_at_local: request.send_at_local.map(Text::into_owned),
                template_name: template.name.into_owned(),
                template_variables: template.variables.map(ToOwned::to_owned),
                image: request.image.map(Text::into_owned),
                actions: request
                    .actions
                    .map(|list| List(list.0.into_iter().map(ActionRequest::into_owned).collect())),
                sound: request.sound.map(Text::into_owned),
                badge: request.badge,
                silent: request.silent,
                sealed: request.sealed.map(ToOwned::to_owned),
            },
        )));
    }

    let shared = SharedFields {
        title: request.title,
        subtitle: request.subtitle,
        text: request.text,
        data: request.data,
        link: request.link,
        category: request.category,
        urgency: request.urgency,
        replace_key: request.replace_key,
        expires_in: request.expires_in,
        send_at: request.send_at,
        send_at_local: request.send_at_local,
        template: request.template,
        image: request.image,
        actions: request.actions,
        sound: request.sound,
        badge: request.badge,
        silent: request.silent,
        sealed: request.sealed,
    };
    let (send, schedule, parts) = finalize_shared(api, app, shared, &HashMap::new(), now)?;
    Ok(ParsedCampaign::Checked {
        name: request.name.map(Into::into),
        audience,
        send: Box::new(send),
        speed: request.speed,
        schedule,
        parts,
    })
}

fn finalize_shared(
    api: &Api,
    app: &App,
    shared: SharedFields<'_>,
    loaded_templates: &HashMap<Box<str>, crate::store::TemplateRecord>,
    now: Millis,
) -> Result<(BatchContent, Schedule, Vec<Part>), ApiError> {
    let CheckedFields {
        content,
        category,
        urgency,
        replace_id,
        schedule,
        lifetime,
    } = shared.check(app, "campaign", now, loaded_templates, false)?;
    let send = BatchContent {
        app: app.name.clone(),
        content,
        category,
        urgency,
        replace_id,
        lifetime,
    };
    let place = InCampaign {
        id: CampaignId::first_at(now),
        part: 0,
        batch: 0,
    };
    let sample = send.message(MessageId::first_at(now), place, now, Vec::new());
    let size = api.node.providers.check_size(&sample);
    size.map_err(ApiError::payload_too_large)?;
    let times = CampaignSchedule {
        send_at: schedule.send_at,
        send_at_local: schedule.send_at_local.as_deref(),
    };
    let parts = parts_of(&times, app, now);
    Ok((send, schedule, parts))
}

impl ParsedCampaign {
    async fn resolve(self, api: &Api, app: &App, now: Millis) -> Result<CheckedCampaign, ApiError> {
        match self {
            Self::Checked {
                name,
                audience,
                send,
                speed,
                schedule,
                parts,
            } => {
                let audience = audience.resolve(api, &app.name).await?;
                Ok(CheckedCampaign {
                    name,
                    audience,
                    send: *send,
                    speed,
                    schedule,
                    parts,
                })
            }
            Self::NeedsTemplate(pending) => {
                let pending = *pending;
                let mut loaded_templates = HashMap::new();
                if crate::templates::check_template_name(&pending.template_name).is_ok()
                    && let Some(record) = api
                        .node
                        .ask(api.node.store.template(&app.name, &pending.template_name))
                        .await?
                {
                    loaded_templates.insert(record.name.clone(), record);
                }
                let shared = SharedFields {
                    title: pending.title,
                    subtitle: pending.subtitle,
                    text: pending.text,
                    data: pending.data.as_deref(),
                    link: pending.link,
                    category: pending.category,
                    urgency: pending.urgency,
                    replace_key: pending.replace_key,
                    expires_in: pending.expires_in,
                    send_at: pending.send_at,
                    send_at_local: pending.send_at_local,
                    template: Some(TemplateRequest {
                        name: pending.template_name,
                        variables: pending.template_variables.as_deref(),
                    }),
                    image: pending.image,
                    actions: pending.actions,
                    sound: pending.sound,
                    badge: pending.badge,
                    silent: pending.silent,
                    sealed: pending.sealed.as_deref(),
                };
                let (send, schedule, parts) =
                    finalize_shared(api, app, shared, &loaded_templates, now)?;
                let audience = pending.audience.resolve(api, &app.name).await?;
                Ok(CheckedCampaign {
                    name: pending.name,
                    audience,
                    send,
                    speed: pending.speed,
                    schedule,
                    parts,
                })
            }
        }
    }
}

/// Answers after the commit: 202 for a new campaign, and 200 for a repeated request.
async fn create(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::CampaignsWrite)?;
    let app = api.app(&app)?;
    let key = idempotency_key(&request.headers)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let id = CampaignId::new();
    let created_at = id.created_at();
    let key = key.map(|key| IdempotencyKey::new(&app.name, &key, "/campaigns", &body));
    let parsed = parse_campaign(&api, app, &body, created_at)?;
    drop(body);
    let checked = parsed.resolve(&api, app, created_at).await?;
    let campaign = NewCampaign {
        id,
        app: checked.send.app,
        name: checked.name,
        audience: checked.audience,
        content: checked.send.content,
        category: checked.send.category,
        urgency: checked.send.urgency,
        options: checked.schedule.options(),
        replace_id: checked.send.replace_id,
        speed: checked.speed,
        lifetime: checked.send.lifetime,
        parts: checked.parts,
    };
    let created = api.node.store.create_campaign(campaign, key, created_at);
    match api.node.ask(created).await? {
        CreatedCampaign::Stored => {
            api.node.dispatcher.wake_campaigns();
            Ok((StatusCode::ACCEPTED, Json(CreatedView { id })).into_response())
        }
        CreatedCampaign::Repeated(id) => Ok(Json(CreatedView { id }).into_response()),
        CreatedCampaign::Conflict => Err(ApiError::idempotency_conflict()),
    }
}

/// Takes the body of `POST /campaigns`.
async fn preview(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    request: UnreadRequest,
) -> Result<Response, ApiError> {
    if caller.require(&app, Permission::CampaignsRead).is_err() {
        caller.require(&app, Permission::CampaignsWrite)?;
    }
    let app = api.app(&app)?;
    let body = request.read(MAX_BODY_BYTES).await?;
    let at = now();
    let parsed = parse_campaign(&api, app, &body, at)?;
    drop(body);
    let checked = parsed.resolve(&api, app, at).await?;
    let plan = CampaignPlan {
        app,
        audience: &checked.audience,
        send: checked.send,
        speed: checked.speed,
        parts: checked.parts,
    };
    let preview = api.node.dispatcher.preview_campaign(&plan, PREVIEW_BUDGET);
    let preview = api.node.ask(preview).await?;
    Ok(Json(CampaignPreviewView::from(&preview)).into_response())
}

/// Newest first.
async fn list(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names(app): Names<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::CampaignsRead)?;
    let app_config = api.app(&app)?;
    let app = &app_config.name;
    let Query(query) = query?;
    let status = query
        .status
        .map(|name| {
            name.parse::<CampaignStatus>().map_err(|_| {
                ApiError::must_be_one_of(
                    "status",
                    CampaignStatus::ALL.iter().map(|known| known.name()),
                )
            })
        })
        .transpose()?;
    let page = page_after_id(CAMPAIGNS, query.limit.as_deref(), query.cursor.as_deref())?;
    let mut found = api
        .node
        .ask(api.node.store.campaigns(app, status, page))
        .await?;
    attach_tracking(&api, app_config, &mut found.campaigns).await?;
    let at = now();
    let view = CampaignListView {
        campaigns: found
            .campaigns
            .iter()
            .map(|record| CampaignView::new(record, at))
            .collect(),
        next_cursor: found.next.map(|id| cursor(CAMPAIGNS, &id)),
    };
    Ok(Json(view).into_response())
}

async fn read(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::CampaignsRead)?;
    let app_config = api.app(&app)?;
    let app = &app_config.name;
    let id: CampaignId = parse(&id, UNKNOWN_CAMPAIGN)?;
    let record = api.node.ask(api.node.store.campaign(app, id)).await?;
    let mut record = record.ok_or_else(|| ApiError::not_found(UNKNOWN_CAMPAIGN))?;
    attach_tracking(&api, app_config, std::slice::from_mut(&mut record)).await?;
    Ok(Json(CampaignView::new(&record, now())).into_response())
}

async fn why(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id, user)): Names<(String, String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::CampaignsRead)?;
    let app = api.app(&app)?;
    let id: CampaignId = parse(&id, UNKNOWN_CAMPAIGN)?;
    check_name("user", &user, MAX_ID_BYTES)?;
    let store = &api.node.store;
    let record = store.campaign_why_data(&app.name, id, &user);
    let Some(mut record) = api.node.ask(record).await? else {
        // Retention counts from the end of a campaign, so only an old one can be deleted already.
        if id.created_at() < now() - millis(api.retention) {
            return Ok(Json(CampaignWhyView::records_deleted(id, &user)).into_response());
        }
        return Err(ApiError::not_found(UNKNOWN_CAMPAIGN));
    };
    attach_tracking(&api, app, std::slice::from_mut(&mut record.campaign)).await?;
    let asked = [(&app.name, &*user)];
    let users = api.node.ask(store.load_users(Lane::Direct, &asked)).await?;
    let why = CampaignWhy {
        record: &record,
        user: &user,
        user_row: users.values().next(),
        rules: &AppRules::from_app(app),
        providers: api.node.providers.enabled(&app.name),
    };
    Ok(Json(why.explain()).into_response())
}

async fn pause(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::CampaignsWrite)?;
    let app_config = api.app(&app)?;
    let app = &app_config.name;
    let id: CampaignId = parse(&id, UNKNOWN_CAMPAIGN)?;
    let change = api.node.ask(api.node.store.pause_campaign(app, id)).await?;
    change_response(&api, app_config, change).await
}

async fn resume(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::CampaignsWrite)?;
    let app_config = api.app(&app)?;
    let app = &app_config.name;
    let id: CampaignId = parse(&id, UNKNOWN_CAMPAIGN)?;
    let change = api
        .node
        .ask(api.node.store.resume_campaign(app, id))
        .await?;
    if matches!(change, CampaignChange::Changed(_)) {
        api.node.dispatcher.wake_campaigns();
    }
    change_response(&api, app_config, change).await
}

async fn cancel(
    State(api): State<Arc<Api>>,
    Extension(caller): Extension<Caller>,
    Names((app, id)): Names<(String, String)>,
) -> Result<Response, ApiError> {
    caller.require(&app, Permission::CampaignsWrite)?;
    let app_config = api.app(&app)?;
    let app = &app_config.name;
    let id: CampaignId = parse(&id, UNKNOWN_CAMPAIGN)?;
    let change = api
        .node
        .ask(api.node.store.cancel_campaign(app, id))
        .await?;
    change_response(&api, app_config, change).await
}

async fn change_response(
    api: &Api,
    app: &App,
    change: CampaignChange,
) -> Result<Response, ApiError> {
    match change {
        CampaignChange::NotFound => Err(ApiError::not_found(UNKNOWN_CAMPAIGN)),
        CampaignChange::AlreadyFinished(_) => Err(ApiError::already_finished()),
        CampaignChange::Changed(mut record) => {
            attach_tracking(api, app, std::slice::from_mut(&mut record)).await?;
            Ok(Json(CampaignView::new(&record, now())).into_response())
        }
    }
}

/// Loads campaign tracking counts from `campaign_tracking` ONLY when `Feature::Tracking` is on
/// for the app; when off, executes zero queries and leaves `delivered` and `opened` as `None`.
async fn attach_tracking(
    api: &Api,
    app: &App,
    records: &mut [crate::store::CampaignRecord],
) -> Result<(), ApiError> {
    if !app.is_on(Feature::Tracking) || records.is_empty() {
        return Ok(());
    }
    let ids: Vec<CampaignId> = records.iter().map(|record| record.id).collect();
    let counts = api.node.ask(api.node.store.campaign_tracking(&ids)).await?;
    for record in records {
        if let Some(&(delivered, opened)) = counts.get(&record.id) {
            record.counts.delivered = delivered;
            record.counts.opened = opened;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::http::header;
    use serde_json::{Value, json};

    use super::*;
    use crate::api::{
        messages::IDEMPOTENCY_KEY,
        testing::{TestApi, json_request},
    };

    const PATH: &str = "/v1/apps/shop/campaigns";

    fn campaign_body() -> Value {
        json!({
            "name": "Spring sale",
            "audience": "everyone",
            "title": "Spring sale",
            "text": "20% off today.",
        })
    }

    #[tokio::test]
    async fn creates_lists_reads_pauses_resumes_and_cancels_campaigns() {
        let api = TestApi::new().await;

        // Create with Idempotency-Key -> 202, repeat -> 200, different body -> 409.
        let mut req = json_request("POST", PATH, campaign_body());
        req.headers_mut().insert(
            header::HeaderName::from_static(IDEMPOTENCY_KEY),
            "cmp-key-1".parse().unwrap(),
        );
        let created = api.send(req).await;
        assert_eq!(created.status, StatusCode::ACCEPTED);
        let id = created.body["id"].as_str().unwrap().to_owned();
        assert!(id.starts_with("cmp_"));

        let mut repeat = json_request("POST", PATH, campaign_body());
        repeat.headers_mut().insert(
            header::HeaderName::from_static(IDEMPOTENCY_KEY),
            "cmp-key-1".parse().unwrap(),
        );
        let repeated = api.send(repeat).await;
        assert_eq!(repeated.status, StatusCode::OK);
        assert_eq!(repeated.body["id"], id);

        let mut conflict_body = campaign_body();
        conflict_body["title"] = json!("Different");
        let mut conflict = json_request("POST", PATH, conflict_body);
        conflict.headers_mut().insert(
            header::HeaderName::from_static(IDEMPOTENCY_KEY),
            "cmp-key-1".parse().unwrap(),
        );
        assert_eq!(api.send(conflict).await.code(), "idempotency_conflict");

        // GET /campaigns/{id}
        let fetched = api.call("GET", &format!("{PATH}/{id}")).await;
        assert_eq!(fetched.status, StatusCode::OK);
        assert_eq!(fetched.body["id"], id);
        assert_eq!(fetched.body["name"], "Spring sale");
        assert_eq!(fetched.body["status"], "running");
        assert_eq!(fetched.body["counts"]["delivered"], Value::Null);
        assert_eq!(fetched.body["counts"]["opened"], Value::Null);
        assert_eq!(fetched.body["parts"].as_array().unwrap().len(), 3);

        // GET /campaigns (paginated list)
        let listed = api.call("GET", &format!("{PATH}?limit=10")).await;
        assert_eq!(listed.status, StatusCode::OK);
        assert_eq!(listed.body["campaigns"].as_array().unwrap().len(), 1);
        assert_eq!(listed.body["next_cursor"], Value::Null);

        // Pause -> Resume -> Cancel -> Cancel again (409 already_finished).
        let paused = api.call("POST", &format!("{PATH}/{id}/pause")).await;
        assert_eq!(paused.status, StatusCode::OK);
        assert_eq!(paused.body["status"], "paused");

        let resumed = api.call("POST", &format!("{PATH}/{id}/resume")).await;
        assert_eq!(resumed.status, StatusCode::OK);
        assert_eq!(resumed.body["status"], "running");

        let cancelled = api.call("POST", &format!("{PATH}/{id}/cancel")).await;
        assert_eq!(cancelled.status, StatusCode::OK);
        assert_eq!(cancelled.body["status"], "cancelled");

        for action in ["pause", "resume", "cancel"] {
            let again = api.call("POST", &format!("{PATH}/{id}/{action}")).await;
            assert_eq!(again.status, StatusCode::CONFLICT, "{action}");
            assert_eq!(again.code(), "already_finished", "{action}");
        }
    }

    #[tokio::test]
    async fn rejects_unsupported_campaign_fields_and_missing_segments() {
        let api = TestApi::new().await;

        for (field, value) in [
            ("group", json!("chat-1")),
            ("only_when_needed", json!(true)),
            ("fallback_after", json!(300)),
            ("speed", json!(0)),
        ] {
            let mut body = campaign_body();
            body[field] = value;
            let answer = api.send_json("POST", PATH, body).await;
            assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
            assert_eq!(answer.code(), "invalid_request", "{field}");
        }

        // Unknown segment -> 404.
        let mut missing_seg = campaign_body();
        missing_seg["audience"] = json!({ "segment": "does-not-exist" });
        let answer = api.send_json("POST", PATH, missing_seg).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert_eq!(answer.code(), "not_found");
    }

    #[tokio::test]
    async fn previews_campaigns_and_resolves_segments() {
        let api = TestApi::new().await;
        assert_eq!(
            api.send_json(
                "PUT",
                "/v1/apps/shop/users/ann/devices/phone",
                json!({
                    "platform": "ios",
                    "address": { "apns": { "token": "aa11", "environment": "production" } },
                    "attributes": { "plan": "pro" },
                }),
            )
            .await
            .status,
            StatusCode::CREATED
        );
        assert_eq!(
            api.send_json(
                "PUT",
                "/v1/apps/shop/segments/pro",
                json!({ "filter": { "attribute": "plan", "is": "pro" } }),
            )
            .await
            .status,
            StatusCode::OK
        );

        let mut body = campaign_body();
        body["audience"] = json!({ "segment": "pro" });
        let preview = api
            .send_json("POST", &format!("{PATH}/preview"), body)
            .await;
        assert_eq!(preview.status, StatusCode::OK);
        assert_eq!(preview.body["counts"]["send"], 1);
        assert_eq!(preview.body["is_complete"], true);
        assert_eq!(preview.body["payloads"].as_array().unwrap().len(), 1);
        assert_eq!(preview.body["payloads"][0]["provider"], "apns");
    }

    #[tokio::test]
    async fn enforces_campaign_permissions() {
        let read_only = TestApi::with_permissions([Permission::CampaignsRead]).await;
        assert_eq!(read_only.call("GET", PATH).await.status, StatusCode::OK);
        assert_eq!(
            read_only
                .send_json("POST", &format!("{PATH}/preview"), campaign_body())
                .await
                .status,
            StatusCode::OK
        );
        assert_eq!(
            read_only
                .send_json("POST", PATH, campaign_body())
                .await
                .status,
            StatusCode::FORBIDDEN
        );

        let write_only = TestApi::with_permissions([Permission::CampaignsWrite]).await;
        assert_eq!(
            write_only
                .send_json("POST", &format!("{PATH}/preview"), campaign_body())
                .await
                .status,
            StatusCode::OK
        );
        assert_eq!(
            write_only.call("GET", PATH).await.status,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn answers_why_not_and_retention_records_deleted() {
        let api = TestApi::with(|config| config.retention = Duration::from_hours(24)).await;
        let old = CampaignId::first_at(now() - 25 * 3_600_000);
        let deleted = api.call("GET", &format!("{PATH}/{old}/users/ann")).await;
        assert_eq!(deleted.status, StatusCode::OK);
        assert_eq!(deleted.body["certainty"], "unknown");
        assert_eq!(deleted.body["reason"]["code"], "records_deleted");

        let unknown = api
            .call("GET", &format!("{PATH}/{}/users/ann", CampaignId::new()))
            .await;
        assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    }
}
