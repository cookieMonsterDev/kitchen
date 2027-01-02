//! The bodies that ask to send messages, and their checks. They run once for each message, so they copy
//! only what the message keeps.

use std::{collections::HashMap, time::Duration};

use reqwest::Url;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    error::ApiError,
    request::{Entries, List, ReadBody, Text, check_name, check_text, hint},
    templates::UNKNOWN_TEMPLATE,
    times::{self, Schedule},
};
use crate::{
    campaigns::moments,
    config::{App, Feature},
    message::{Content, Extras, MAX_LIFE, Message, Options, Positions, Recipient},
    model::{MessageId, Millis, ReplaceId, Urgency, millis},
    providers::Providers,
    rich, rules, sealing,
    store::TemplateRecord,
    story::Story,
    templates,
};

/// 1,000 messages of 4 KB.
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Of a user or a device.
pub const MAX_ID_BYTES: usize = 255;

const MAX_MESSAGES: usize = 1000;
const MAX_RECIPIENTS: usize = 1000;
/// Of all messages of a request.
const MAX_ALL_RECIPIENTS: usize = 10_000;
const MAX_DATA_ENTRIES: usize = 100;
pub const MAX_CATEGORY_BYTES: usize = 64;
pub const MAX_REPLACE_KEY_BYTES: usize = 255;
const MAX_LINK_BYTES: usize = 2000;
pub const MAX_ACTIONS: usize = 3;
const MIN_FALLBACK_AFTER: u32 = 60;
const MAX_FALLBACK_AFTER: u32 = 86_400;

/// The body of `POST /messages`, and an element of a batch.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageRequest<'a> {
    /// Read later, when it is known how many recipients the request may still have.
    #[serde(borrow)]
    to: &'a RawValue,
    title: Option<Text<'a>>,
    subtitle: Option<Text<'a>>,
    text: Option<Text<'a>>,
    data: Option<&'a RawValue>,
    link: Option<Text<'a>>,
    category: Option<Text<'a>>,
    urgency: Option<Text<'a>>,
    replace_key: Option<Text<'a>>,
    expires_in: Option<u32>,
    send_at: Option<Text<'a>>,
    send_at_local: Option<Text<'a>>,
    template: Option<TemplateRequest<'a>>,
    image: Option<Text<'a>>,
    actions: Option<List<ActionRequest<'a>, MAX_ACTIONS>>,
    sound: Option<Text<'a>>,
    badge: Option<u32>,
    silent: Option<bool>,
    group: Option<Text<'a>>,
    only_when_needed: Option<bool>,
    fallback_after: Option<u32>,
    sealed: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateRequest<'a> {
    #[serde(borrow)]
    pub name: Text<'a>,
    pub variables: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequest<'a> {
    #[serde(borrow)]
    id: Text<'a>,
    title: Text<'a>,
    link: Option<Text<'a>>,
}

impl ActionRequest<'_> {
    pub fn into_owned(self) -> ActionRequest<'static> {
        ActionRequest {
            id: self.id.into_owned(),
            title: self.title.into_owned(),
            link: self.link.map(Text::into_owned),
        }
    }
}

/// The body of `POST /messages/batch`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchRequest<'a> {
    #[serde(borrow)]
    messages: List<MessageRequest<'a>, MAX_MESSAGES>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct To<'a> {
    #[serde(borrow)]
    user: Option<Text<'a>>,
    users: Option<List<Text<'a>, MAX_RECIPIENTS>>,
    device: Option<DeviceName<'a>>,
    devices: Option<List<DeviceName<'a>, MAX_RECIPIENTS>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceName<'a> {
    #[serde(borrow)]
    user: Text<'a>,
    device: Text<'a>,
}

/// What it takes to check a message and to make it from its request.
pub struct SendContext<'a> {
    pub app: &'a App,
    pub providers: &'a Providers,
    /// Templates pre-loaded for this request. Empty unless a request names a template and the
    /// feature is on.
    pub templates: &'a HashMap<Box<str>, TemplateRecord>,
    /// Goes back to the caller with the events of the message.
    pub trace: Option<String>,
}

/// Unique valid template names referenced by a single message body, without loading anything when
/// the feature is off or no template is named.
pub fn message_template_names(body: &ReadBody, app: &App) -> Result<Vec<Box<str>>, ApiError> {
    if !app.is_on(Feature::Templates) {
        return Ok(Vec::new());
    }
    let request: MessageRequest = body.parse()?;
    let mut names = Vec::new();
    if let Some(template) = &request.template
        && templates::check_template_name(&template.name).is_ok()
    {
        names.push(Box::<str>::from(&*template.name));
    }
    Ok(names)
}

/// Unique valid template names referenced by a batch request.
pub fn batch_template_names(body: &ReadBody, app: &App) -> Result<Vec<Box<str>>, ApiError> {
    if !app.is_on(Feature::Templates) {
        return Ok(Vec::new());
    }
    let batch: BatchRequest = body.parse().map_err(|error| match wrong_message(body) {
        Some(index) => error.in_message(index),
        None => error,
    })?;
    let mut names: Vec<Box<str>> = batch
        .messages
        .0
        .iter()
        .filter_map(|request| {
            let name = &request.template.as_ref()?.name;
            templates::check_template_name(name)
                .ok()
                .map(|()| Box::<str>::from(&**name))
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

/// Reads one message.
pub fn read_message(body: &ReadBody, context: &SendContext<'_>) -> Result<Vec<Message>, ApiError> {
    let request: MessageRequest = body.parse()?;
    Ok(vec![request.check(context, MessageId::new())?])
}

/// Reads all messages of a batch, whose IDs follow each other.
pub fn read_batch(body: &ReadBody, context: &SendContext<'_>) -> Result<Vec<Message>, ApiError> {
    let batch: BatchRequest = body.parse().map_err(|error| match wrong_message(body) {
        Some(index) => error.in_message(index),
        None => error,
    })?;
    if batch.messages.0.is_empty() || batch.messages.is_too_long() {
        let message = format!("messages must have 1 to {MAX_MESSAGES} elements");
        return Err(ApiError::invalid_request(message));
    }
    let first = MessageId::new();
    let mut messages = Vec::with_capacity(batch.messages.0.len());
    let mut recipients = 0;
    for (index, request) in batch.messages.0.into_iter().enumerate() {
        let message = request
            .check(context, first.nth(index as u32))
            .map_err(|error| error.in_message(index))?;
        recipients += message.recipients.len();
        if recipients > MAX_ALL_RECIPIENTS {
            let message = format!("a request can have at most {MAX_ALL_RECIPIENTS} recipients");
            return Err(ApiError::too_many_recipients(message));
        }
        messages.push(message);
    }
    Ok(messages)
}

/// The first message of a batch that cannot be parsed. Only looked for after an error, which knows its
/// line and column, but not the message.
fn wrong_message(body: &ReadBody) -> Option<usize> {
    #[derive(Deserialize)]
    struct RawBatch<'a> {
        #[serde(borrow)]
        messages: List<&'a RawValue, MAX_MESSAGES>,
    }

    let batch: RawBatch = body.parse().ok()?;
    let is_wrong = |message: &&RawValue| from_raw::<MessageRequest>(message).is_err();
    batch.messages.0.iter().position(is_wrong)
}

fn from_raw<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> serde_json::Result<T> {
    serde_json::from_str(raw.get())
}

impl MessageRequest<'_> {
    fn check(self, context: &SendContext<'_>, id: MessageId) -> Result<Message, ApiError> {
        let app = context.app;
        let recipients = check_recipients(self.to)?;
        let group = if let Some(group) = self.group {
            rules::grouping::check(
                app,
                &group,
                self.replace_key.is_some(),
                self.silent.unwrap_or(false),
            )?;
            Some(Box::<str>::from(group))
        } else {
            None
        };
        if let Some(after) = self.fallback_after
            && !(MIN_FALLBACK_AFTER..=MAX_FALLBACK_AFTER).contains(&after)
        {
            let message = format!(
                "fallback_after must be from {MIN_FALLBACK_AFTER} to {MAX_FALLBACK_AFTER} seconds"
            );
            return Err(ApiError::invalid_request(message));
        }
        let is_only_when_needed = self.only_when_needed.unwrap_or(false);
        let shared = SharedFields {
            title: self.title,
            subtitle: self.subtitle,
            text: self.text,
            data: self.data,
            link: self.link,
            category: self.category,
            urgency: self.urgency,
            replace_key: self.replace_key,
            expires_in: self.expires_in,
            send_at: self.send_at,
            send_at_local: self.send_at_local,
            template: self.template,
            image: self.image,
            actions: self.actions,
            sound: self.sound,
            badge: self.badge,
            silent: self.silent,
            sealed: self.sealed,
        };
        let checked = shared.check(
            app,
            "message",
            id.created_at(),
            context.templates,
            group.is_some(),
        )?;
        let has_fallback = self.fallback_after.is_some();
        rules::needed::check(app, is_only_when_needed, has_fallback, checked.lifetime)?;
        let expires_at = if let Some(send_at) = checked.schedule.send_at {
            send_at.saturating_add(checked.lifetime)
        } else if let Some(local) = checked.schedule.send_at_local.as_deref() {
            let latest = moments::latest_moment(local, id.created_at());
            // Keep room for one try at the latest time zone when `expires_in` is 0.
            let life = if checked.lifetime == 0 {
                5_000
            } else {
                checked.lifetime
            };
            latest.saturating_add(life)
        } else {
            // From the time in the ID, so that `expires_in: 0` can be seen: then both are equal.
            id.created_at() + checked.lifetime
        };
        let replace_id = group
            .as_deref()
            .map(|name| ReplaceId::of_group(&app.name, name))
            .or(checked.replace_id);
        let options = Options {
            group,
            only_when_needed: is_only_when_needed,
            fallback_after: self.fallback_after,
            ..checked.schedule.options().unwrap_or_default()
        };
        let has_options = options != Options::default();
        let message = Message {
            id,
            app: app.name.clone(),
            lane: checked.urgency.lane(),
            urgency: checked.urgency,
            replace_id,
            expires_at,
            recipients,
            category: checked.category,
            content: checked.content,
            is_partial: false,
            story: Story::default(),
            traceparent: context.trace.as_deref().map(Into::into),
            campaign: None,
            options: has_options.then(|| Box::new(options)),
            done: Positions::default(),
        };
        let size = context.providers.check_size(&message);
        size.map_err(ApiError::payload_too_large)?;
        Ok(message)
    }
}

/// The fields that a message and a campaign have in common.
pub struct SharedFields<'a> {
    pub title: Option<Text<'a>>,
    pub subtitle: Option<Text<'a>>,
    pub text: Option<Text<'a>>,
    pub data: Option<&'a RawValue>,
    pub link: Option<Text<'a>>,
    pub category: Option<Text<'a>>,
    pub urgency: Option<Text<'a>>,
    pub replace_key: Option<Text<'a>>,
    pub expires_in: Option<u32>,
    pub send_at: Option<Text<'a>>,
    pub send_at_local: Option<Text<'a>>,
    pub template: Option<TemplateRequest<'a>>,
    pub image: Option<Text<'a>>,
    pub actions: Option<List<ActionRequest<'a>, MAX_ACTIONS>>,
    pub sound: Option<Text<'a>>,
    pub badge: Option<u32>,
    pub silent: Option<bool>,
    pub sealed: Option<&'a RawValue>,
}

/// [`SharedFields`] after their checks.
pub struct CheckedFields {
    pub content: Content,
    pub category: Option<Box<str>>,
    pub urgency: Urgency,
    pub replace_id: Option<ReplaceId>,
    pub schedule: Schedule,
    /// `expires_in`, or the default of the app.
    pub lifetime: Millis,
}

impl SharedFields<'_> {
    /// `what` is the word for the errors: `message` or `campaign`.
    pub fn check(
        self,
        app: &App,
        what: &str,
        now: Millis,
        loaded_templates: &HashMap<Box<str>, TemplateRecord>,
        has_group: bool,
    ) -> Result<CheckedFields, ApiError> {
        let urgency = match &self.urgency {
            Some(name) => name.parse().map_err(|_| {
                ApiError::must_be_one_of("urgency", Urgency::ALL.iter().map(|known| known.name()))
            })?,
            None => Urgency::Normal,
        };
        if let Some(category) = &self.category {
            check_name("category", category, MAX_CATEGORY_BYTES)?;
            if !app.categories.is_empty() && !app.categories.contains_key(&**category) {
                let message = format!("category is not in `apps.{}.categories`", app.name);
                return Err(ApiError::unknown_category(message));
            }
        }
        if let Some(replace_key) = &self.replace_key {
            check_name("replace_key", replace_key, MAX_REPLACE_KEY_BYTES)?;
        }
        let schedule = times::check(self.send_at.as_deref(), self.send_at_local.as_deref(), now)?;
        let is_silent = self.silent.unwrap_or(false);
        let has_inline_text =
            self.title.is_some() || self.subtitle.is_some() || self.text.is_some();
        let has_template = self.template.is_some();
        let rendered_template = if let Some(template) = &self.template {
            let Some(config) = app.templates.as_ref() else {
                return Err(ApiError::feature_off(
                    "templates",
                    &app.name,
                    Feature::Templates.setting(),
                ));
            };
            if has_inline_text {
                return Err(ApiError::invalid_request(
                    "cannot combine template with title, subtitle or text",
                ));
            }
            if is_silent {
                return Err(ApiError::invalid_request(
                    "a silent message cannot use a template",
                ));
            }
            templates::check_template_name(&template.name)?;
            let variables = templates::parse_variables(template.variables)?;
            let record = loaded_templates
                .get(&*template.name)
                .ok_or_else(|| ApiError::not_found(UNKNOWN_TEMPLATE))?;
            Some(templates::render_all(
                &record.languages,
                &record.variables,
                &variables,
                &config.fallback_language,
            )?)
        } else {
            None
        };
        if self.actions.as_ref().is_some_and(List::is_too_long) {
            let message = format!("actions can have at most {MAX_ACTIONS} entries");
            return Err(ApiError::invalid_request(message));
        }
        let action_inputs: Option<Vec<rich::ActionInput<'_>>> = self.actions.as_ref().map(|list| {
            list.0
                .iter()
                .map(|action| rich::ActionInput {
                    id: &action.id,
                    title: &action.title,
                    link: action.link.as_deref(),
                })
                .collect()
        });
        let checked_rich = rich::check(rich::RichInput {
            image: self.image.as_deref(),
            actions: action_inputs.as_deref(),
            sound: self.sound.as_deref(),
            badge: self.badge,
            silent: is_silent,
            has_visible_text: has_inline_text || has_template,
        })?;
        let has_plaintext_fields = has_inline_text
            || has_template
            || self.data.is_some()
            || self.link.is_some()
            || !checked_rich.is_empty();
        let sealed = self
            .sealed
            .map(|raw| sealing::check(app, what, raw, has_plaintext_fields, has_group))
            .transpose()?
            .unwrap_or_default();
        let is_backend_sealed = !sealed.is_empty();
        let lifetime = self.expires_in.map_or(app.default_expiry, |seconds| {
            Duration::from_secs(seconds.into())
        });
        if lifetime > MAX_LIFE {
            let longest = MAX_LIFE.as_secs();
            let message = format!("expires_in must be from 0 to {longest} seconds");
            return Err(ApiError::invalid_request(message));
        }
        let replace_key = self.replace_key.as_deref();
        let mut content = check_content(
            app,
            what,
            [self.title, self.subtitle, self.text],
            self.data,
            self.link,
            is_silent,
            rendered_template.is_some(),
            is_backend_sealed,
        )?;
        if !checked_rich.is_empty() || rendered_template.is_some() || is_backend_sealed {
            let (translations, fallback_language) = match rendered_template {
                Some((translations, fallback)) => (translations, Some(fallback)),
                None => (Default::default(), None),
            };
            content.extras = Some(Box::new(Extras {
                image: checked_rich.image,
                actions: checked_rich.actions,
                sound: checked_rich.sound,
                badge: checked_rich.badge,
                is_silent: checked_rich.is_silent,
                translations,
                fallback_language,
                sealed,
                ..Extras::default()
            }));
        }
        Ok(CheckedFields {
            content,
            category: self.category.map(Into::into),
            urgency,
            replace_id: replace_key.map(|key| ReplaceId::of(&app.name, key)),
            schedule,
            lifetime: millis(lifetime),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn check_content(
    app: &App,
    what: &str,
    [title, subtitle, text]: [Option<Text<'_>>; 3],
    data: Option<&RawValue>,
    link: Option<Text<'_>>,
    is_silent: bool,
    has_template: bool,
    is_backend_sealed: bool,
) -> Result<Content, ApiError> {
    let texts = [("title", &title), ("subtitle", &subtitle), ("text", &text)];
    let given = texts.map(|(name, text)| (name, text.as_deref().unwrap_or_default()));
    for (name, text) in given {
        check_text(name, text)?;
    }
    if !is_silent
        && !has_template
        && !is_backend_sealed
        && given.iter().all(|(_, text)| text.is_empty())
    {
        let message = format!("a {what} needs a title, a subtitle or a text");
        return Err(ApiError::invalid_request(message));
    }
    match &link {
        Some(link) => {
            check_name("link", link, MAX_LINK_BYTES)?;
            if Url::parse(link).is_err() {
                return Err(ApiError::invalid_request("link must be a complete URL"));
            }
        }
        // Browsers show no notification without one.
        None if !is_silent && !is_backend_sealed => {
            let web_push = app.web_push.as_ref();
            if web_push.is_some_and(|config| config.default_link.is_none()) {
                let message = format!(
                    "link is needed for browsers, because `apps.{}.web_push.default_link` is not set",
                    app.name
                );
                return Err(ApiError::invalid_request(message));
            }
        }
        None => {}
    }
    let has_data = data.map_or(Ok(false), check_data)?;
    Ok(Content {
        title: title.map(Into::into),
        subtitle: subtitle.map(Into::into),
        text: text.map(Into::into),
        data: data.filter(|_| has_data).map(ToOwned::to_owned),
        link: link.map(Into::into),
        extras: None,
    })
}

/// Tells whether there are entries.
fn check_data(data: &RawValue) -> Result<bool, ApiError> {
    let entries = from_raw::<Entries<Text, MAX_DATA_ENTRIES>>(data);
    let Entries(mut entries) = entries.map_err(|_| {
        ApiError::invalid_request("data must be an object whose values are strings")
    })?;
    if entries.len() > MAX_DATA_ENTRIES {
        let message = format!("data can have at most {MAX_DATA_ENTRIES} entries");
        return Err(ApiError::invalid_request(message));
    }
    for (name, value) in &entries {
        check_text("data", name)?;
        check_text("data", value)?;
        if is_reserved(name) {
            return Err(ApiError::invalid_request(
                "data has a key that providers reserve: `aps`, `from`, `message_type`, `gcm`, \
                 `sous_push`, or one that begins with `google` or `gcm.`",
            ));
        }
    }
    entries.sort_unstable_by(|(one, _), (other, _)| str::cmp(one, other));
    if entries.windows(2).any(|pair| *pair[0].0 == *pair[1].0) {
        return Err(ApiError::invalid_request("data has a key twice"));
    }
    Ok(!entries.is_empty())
}

fn is_reserved(name: &str) -> bool {
    matches!(name, "aps" | "from" | "message_type" | "gcm" | "sous_push")
        || name.starts_with("google")
        || name.starts_with("gcm.")
}

/// Users or devices that are named twice become one.
pub(super) fn check_recipients(to: &RawValue) -> Result<Vec<Recipient>, ApiError> {
    let to: To =
        from_raw(to).map_err(|error| ApiError::invalid_request(format!("to: {}", hint(&error))))?;
    let mut recipients = match (to.user, to.users, to.device, to.devices) {
        (Some(user), None, None, None) => vec![recipient(user, None)?],
        (None, Some(users), None, None) => {
            let users = check_count(users)?.into_iter();
            let recipients = users.map(|user| recipient(user, None));
            recipients.collect::<Result<_, _>>()?
        }
        (None, None, Some(name), None) => vec![recipient(name.user, Some(name.device))?],
        (None, None, None, Some(names)) => {
            let names = check_count(names)?.into_iter();
            let recipients = names.map(|name| recipient(name.user, Some(name.device)));
            recipients.collect::<Result<_, _>>()?
        }
        _ => {
            return Err(ApiError::invalid_request(
                "to must have exactly one of `user`, `users`, `device` and `devices`",
            ));
        }
    };
    recipients.sort_unstable();
    recipients.dedup();
    Ok(recipients)
}

fn check_count<T>(list: List<T, MAX_RECIPIENTS>) -> Result<Vec<T>, ApiError> {
    if list.is_too_long() {
        let message = format!(
            "a message can have at most {MAX_RECIPIENTS} recipients; send several messages in a batch"
        );
        return Err(ApiError::too_many_recipients(message));
    }
    if list.0.is_empty() {
        let message = "to must name at least one user or device";
        return Err(ApiError::invalid_request(message));
    }
    Ok(list.0)
}

fn recipient(user: Text<'_>, device: Option<Text<'_>>) -> Result<Recipient, ApiError> {
    check_name("the ID of a user", &user, MAX_ID_BYTES)?;
    if let Some(device) = &device {
        check_name("the ID of a device", device, MAX_ID_BYTES)?;
    }
    Ok(Recipient {
        user: user.into(),
        device: device.map(Into::into),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        model::Lane,
        testing::{APP, user, user_device},
    };

    /// The valid request `{"to": {"user": "ann"}, "title": "Hello"}` with these other fields.
    fn request(fields: Value) -> Value {
        let mut request = json!({ "to": { "user": "ann" }, "title": "Hello" });
        for (name, value) in fields.as_object().unwrap() {
            request[name] = value.clone();
        }
        request
    }

    /// What `read` makes of a request for this app.
    fn read_with<T>(
        app: &App,
        body: impl ToString,
        read: impl FnOnce(&ReadBody, &SendContext<'_>) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let empty = HashMap::new();
        let context = SendContext {
            app,
            providers: &Providers::fake(APP, Vec::new()),
            templates: &empty,
            trace: None,
        };
        read(&ReadBody::for_tests(body.to_string()), &context)
    }

    fn read_for(app: &App, fields: Value) -> Result<Message, ApiError> {
        let messages = read_with(app, request(fields), read_message)?;
        let [message] = <[_; 1]>::try_from(messages).unwrap();
        Ok(message)
    }

    /// The message with these fields.
    fn read(fields: Value) -> Message {
        read_for(&App::for_tests(APP), fields).unwrap()
    }

    fn refuse(app: &App, fields: Value) -> ApiError {
        read_for(app, fields).unwrap_err()
    }

    fn batch(app: &App, messages: &[Value]) -> Result<Vec<Message>, ApiError> {
        read_with(app, json!({ "messages": messages }), read_batch)
    }

    #[test]
    fn reads_all_fields() {
        let message = read(json!({
            "to": { "devices": [
                { "user": "bob", "device": "phone" },
                { "user": "ann", "device": "phone" },
                { "user": "bob", "device": "phone" },
            ] },
            "title": "Your \"order\"",
            "subtitle": "No. 7",
            "text": "Zürich",
            "data": { "order": "7" },
            "link": "https://shop.example/orders/7",
            "category": "orders",
            "urgency": "urgent",
            "replace_key": "order-7",
            "expires_in": 60,
        }));
        let recipients = [user_device("ann", "phone"), user_device("bob", "phone")];
        assert_eq!(message.recipients, recipients);
        assert_eq!(message.app, "shop".into());
        assert_eq!(
            (message.urgency, message.lane),
            (Urgency::Urgent, Lane::Urgent)
        );
        assert_eq!(message.category.as_deref(), Some("orders"));
        assert_eq!(
            message.replace_id,
            Some(ReplaceId::of(&"shop".into(), "order-7"))
        );
        assert_eq!(message.expires_at - message.id.created_at(), 60_000);
        assert_eq!((message.is_partial, message.traceparent), (false, None));
        assert!(message.story.is_empty());
        let content = json!({
            "title": "Your \"order\"",
            "subtitle": "No. 7",
            "text": "Zürich",
            "data": { "order": "7" },
            "link": "https://shop.example/orders/7",
        });
        assert_eq!(json!(message.content), content);
    }

    #[test]
    fn only_recipients_and_a_text_are_needed() {
        let message = read(json!({}));
        assert_eq!(message.recipients, [user("ann")]);
        assert_eq!(
            (message.urgency, message.lane),
            (Urgency::Normal, Lane::Direct)
        );
        assert_eq!((&message.category, message.replace_id), (&None, None));
        // The default of the app.
        assert_eq!(message.expires_at - message.id.created_at(), 24 * 3_600_000);
        assert_eq!(json!(message.content), json!({ "title": "Hello" }));

        // The same as fields that are not there.
        let message = read(json!({ "data": {}, "category": null, "expires_in": null }));
        assert_eq!(json!(message.content), json!({ "title": "Hello" }));
        let message = read(json!({ "expires_in": 0 }));
        assert_eq!(message.expires_at, message.id.created_at());
    }

    #[test]
    fn names_the_field_that_is_wrong() {
        let long = |length| "x".repeat(length);
        let many_entries: serde_json::Map<_, _> = (0..101)
            .map(|number| (number.to_string(), json!("x")))
            .collect();
        let app = App::for_tests(APP);
        for (fields, expected) in [
            (json!({ "title": "" }), "a message needs a title"),
            (json!({ "title": null }), "a message needs a title"),
            (json!({ "title": "a\0" }), "title must not have U+0000"),
            (json!({ "subtitle": "a\0" }), "subtitle must not"),
            (json!({ "text": "a\0" }), "text must not"),
            (json!({ "urgency": "high" }), "urgency must be"),
            (json!({ "expires_in": 2_419_201 }), "expires_in must be"),
            (
                json!({ "category": "" }),
                "category must have 1 to 64 bytes",
            ),
            (json!({ "category": long(65) }), "category must have"),
            (json!({ "category": "a\0" }), "category must not"),
            (
                json!({ "replace_key": "" }),
                "replace_key must have 1 to 255",
            ),
            (json!({ "replace_key": long(256) }), "replace_key must have"),
            (json!({ "replace_key": "\0" }), "replace_key must not"),
            (
                json!({ "link": "/orders/7" }),
                "link must be a complete URL",
            ),
            (
                json!({ "link": long(2001) }),
                "link must have 1 to 2000 bytes",
            ),
            (
                json!({ "link": "https://shop.example/\0" }),
                "link must not",
            ),
            (json!({ "data": [] }), "data must be an object"),
            (json!({ "data": { "order": 7 } }), "data must be an object"),
            (json!({ "data": { "a\0": "x" } }), "data must not"),
            (json!({ "data": { "a": "\0" } }), "data must not"),
            (json!({ "data": many_entries }), "data can have at most 100"),
        ] {
            let error = refuse(&app, fields.clone());
            assert_eq!(
                (error.status(), error.code()),
                (422, "invalid_request"),
                "{fields}"
            );
            assert!(error.message().starts_with(expected), "{error:?}");
        }
    }

    #[test]
    fn refuses_data_that_providers_reserve() {
        let app = App::for_tests(APP);
        for name in [
            "aps",
            "from",
            "message_type",
            "gcm",
            "gcm.notification.title",
            "google.sent_time",
            "googleish",
            "sous_push",
        ] {
            let error = refuse(&app, json!({ "data": { name: "x" } }));
            assert!(error.message().starts_with("data has a key"), "{name}");
        }
        read(json!({ "data": { "gcmail": "x", "apsis": "x", "from_ann": "x" } }));

        let twice = r#"{"to": {"user": "ann"}, "text": "a", "data": {"a": "1", "\u0061": "2"}}"#;
        let error = read_with(&app, twice, read_message).unwrap_err();
        assert_eq!(error.message(), "data has a key twice");
    }

    #[test]
    fn a_message_names_its_recipients_in_one_way() {
        let ann = json!({ "user": "ann", "device": "phone" });
        let users: Vec<_> = (0..1001).map(|number| number.to_string()).collect();
        let app = App::for_tests(APP);
        for (to, expected) in [
            (json!({}), "to must have exactly one of"),
            (
                json!({ "user": "ann", "device": ann }),
                "to must have exactly",
            ),
            (json!({ "users": [] }), "to must name at least one"),
            (json!({ "devices": [] }), "to must name at least one"),
            (json!({ "user": "" }), "the ID of a user must have 1 to 255"),
            (
                json!({ "users": ["ann", "x".repeat(256)] }),
                "the ID of a user",
            ),
            (json!({ "user": "ann\0" }), "the ID of a user must not"),
            (
                json!({ "device": { "user": "ann", "device": "" } }),
                "the ID of a device",
            ),
            (
                json!({ "device": { "user": "ann" } }),
                "to: missing field `device`",
            ),
            (json!({ "topic": "news" }), "to: expected one of `user`"),
            (json!("ann"), "to: expected an object"),
        ] {
            let error = refuse(&app, json!({ "to": to }));
            assert_eq!(error.code(), "invalid_request", "{to}");
            assert!(error.message().starts_with(expected), "{error:?}");
        }
        let too_many = refuse(&app, json!({ "to": { "users": users } }));
        assert_eq!(
            (too_many.status(), too_many.code()),
            (422, "too_many_recipients")
        );

        let message = read(json!({ "to": { "users": users[..1000] } }));
        assert_eq!(message.recipients.len(), 1000);
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        let app = App::for_tests(APP);
        for (body, status, message) in [
            ("{", 400, "EOF while parsing an object at line 1 column 1"),
            (
                r#"{"title": 7}"#,
                422,
                "line 1 column 11: expected a string",
            ),
            (
                r#"{"title": "a"}"#,
                422,
                "line 1 column 14: missing field `to`",
            ),
            (
                r#"{"to": 1, "to": 2}"#,
                422,
                "line 1 column 14: duplicate field `to`",
            ),
            ("[]", 422, "line 1 column 2: expected an object"),
        ] {
            let error = read_with(&app, body, read_message).unwrap_err();
            assert_eq!((error.status(), error.message()), (status, message));
        }
        for field in ["unknown_field", "another_unknown", "not_a_field"] {
            let error = refuse(&app, json!({ field: "x" }));
            assert_eq!(error.code(), "invalid_request");
            assert!(error.message().contains("expected one of `to`"), "{field}");
        }
    }

    #[test]
    fn an_error_quotes_nothing_of_the_request() {
        let app = App::for_tests(APP);
        let secret = "hunter2";
        for fields in [
            json!({ secret: "x" }),
            json!({ "expires_in": secret }),
            json!({ "title": { secret: secret } }),
            json!({ "to": secret }),
            json!({ "to": { secret: "x" } }),
            json!({ "to": { "user": { "id": secret } } }),
            json!({ "to": { "users": secret } }),
            json!({ "urgency": secret }),
            json!({ "category": secret.repeat(100) }),
            json!({ "link": secret }),
            json!({ "data": secret }),
            json!({ "data": { secret: 1 } }),
            json!({ "data": { "google.hunter2": "x" } }),
        ] {
            let error = refuse(&app, fields);
            assert_eq!(error.status(), 422);
            assert!(!error.message().contains(secret), "{error:?}");
        }
    }

    #[test]
    fn an_app_can_limit_the_categories() {
        let app = App {
            categories: [(
                "orders".into(),
                crate::config::CategoryConfig {
                    name: None,
                    is_required: false,
                    default_on: true,
                },
            )]
            .into(),
            ..App::bare(APP)
        };
        let error = refuse(&app, json!({ "category": "news" }));
        assert_eq!((error.status(), error.code()), (422, "unknown_category"));
        assert_eq!(error.message(), "category is not in `apps.shop.categories`");
        read_for(&app, json!({ "category": "orders" })).unwrap();
    }

    #[test]
    fn a_browser_needs_a_link() {
        let mut app = App::for_tests(APP);
        app.web_push.as_mut().unwrap().default_link = None;
        let error = refuse(&app, json!({}));
        assert!(error.message().starts_with("link is needed"), "{error:?}");
        read_for(&app, json!({ "link": "https://shop.example" })).unwrap();
    }

    #[test]
    fn an_error_in_a_batch_names_the_message() {
        let app = App::for_tests(APP);
        for (wrong, expected) in [
            (
                request(json!({ "urgency": "high" })),
                "messages[1]: urgency",
            ),
            (
                request(json!({ "unknown_field": true })),
                "messages[1]: line 1 column ",
            ),
            (json!({ "title": "a" }), "messages[1]: line 1 column "),
            (request(json!({ "to": {} })), "messages[1]: to must"),
        ] {
            let error = batch(&app, &[request(json!({})), wrong.clone(), wrong]).unwrap_err();
            assert_eq!(error.status(), 422);
            assert!(error.message().starts_with(expected), "{error:?}");
        }
        let no_list = read_with(&app, json!({ "messages": 1 }), read_batch);
        let error = no_list.unwrap_err();
        assert_eq!(error.message(), "line 1 column 13: expected a list");
    }

    #[test]
    fn a_batch_has_limits() {
        let app = App::for_tests(APP);
        for count in [0, 1001] {
            let error = batch(&app, &vec![request(json!({})); count]).unwrap_err();
            assert_eq!(error.message(), "messages must have 1 to 1000 elements");
        }
        let users: Vec<_> = (0..1000).map(|number| number.to_string()).collect();
        let large = request(json!({ "to": { "users": users } }));
        let mut messages = vec![large; 10];
        assert_eq!(batch(&app, &messages).unwrap().len(), 10);
        messages.push(request(json!({})));
        let error = batch(&app, &messages).unwrap_err();
        assert_eq!(error.code(), "too_many_recipients");
    }

    #[test]
    fn copies_only_what_a_message_keeps() {
        let app = App::for_tests(APP);
        let empty = HashMap::new();
        let context = SendContext {
            app: &app,
            providers: &Providers::fake(APP, Vec::new()),
            templates: &empty,
            trace: None,
        };
        let body = request(json!({ "text": "Zürich", "data": { "order": "7" } }));
        let body = ReadBody::for_tests(body.to_string());
        let read = || read_message(&body, &context).unwrap();
        read();
        let mut messages = Vec::new();
        let allocations = allocation_counter::measure(|| messages = read());
        // The list of messages, that of recipients, the user, three parts of the content, and the
        // entries of the data while they are checked.
        assert_eq!(allocations.count_total, 7);
    }

    #[test]
    fn reads_send_at_and_send_at_local_and_counts_expiry_from_send_at() {
        let now = crate::model::now();
        let future = crate::model::timestamp(now + 3_600_000).to_string();
        let msg = read(json!({ "send_at": future, "expires_in": 60 }));
        let opts = msg.options.as_deref().unwrap();
        let send_at = opts.send_at.unwrap();
        assert_eq!(msg.due_at(), send_at);
        assert_eq!(msg.expires_at - send_at, 60_000);

        let local_dt = jiff::tz::TimeZone::UTC
            .to_datetime(crate::model::timestamp(now + 3_600_000))
            .strftime("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let local = read(json!({ "send_at_local": local_dt, "expires_in": 60 }));
        let local_opts = local.options.as_deref().unwrap();
        assert_eq!(local_opts.send_at, None);
        assert_eq!(local_opts.send_at_local.as_deref(), Some(local_dt.as_str()));
        assert!(local.expires_at > now + 3_600_000);

        let app = App::for_tests(APP);
        let both = refuse(
            &app,
            json!({ "send_at": future, "send_at_local": local_dt }),
        );
        assert_eq!(both.status(), 422);
        let too_far = crate::model::timestamp(now + 366 * 86_400_000).to_string();
        assert_eq!(refuse(&app, json!({ "send_at": too_far })).status(), 422);
    }

    #[test]
    fn group_requires_feature_and_derives_group_replace_id() {
        let mut app = App::for_tests(APP);
        let off = refuse(&app, json!({ "group": "chat-12" }));
        assert_eq!((off.status(), off.code()), (409, "feature_off"));
        assert!(off.message().contains("apps.shop.grouping"));

        app.grouping = Some(crate::config::GroupingConfig {
            window: Duration::from_secs(30),
            text: std::collections::BTreeMap::from([(
                "en".into(),
                "{{ count }} new messages".into(),
            )]),
        });
        let msg = read_for(&app, json!({ "group": "chat-12" })).unwrap();
        assert_eq!(
            msg.options.as_deref().and_then(|o| o.group.as_deref()),
            Some("chat-12")
        );
        assert_eq!(
            msg.replace_id,
            Some(ReplaceId::of_group(&app.name, "chat-12"))
        );
        assert_ne!(msg.replace_id, Some(ReplaceId::of(&app.name, "chat-12")));

        assert_eq!(
            refuse(&app, json!({ "group": "chat-12", "replace_key": "k" })).status(),
            422
        );
        assert_eq!(
            refuse(
                &app,
                json!({ "title": null, "silent": true, "group": "chat-12" })
            )
            .status(),
            422
        );
    }

    #[test]
    fn a_message_can_wait_for_its_user_and_name_another_way() {
        let mut app = App::for_tests(APP);
        for (fields, setting) in [
            (json!({ "only_when_needed": true }), "only_when_needed"),
            (json!({ "fallback_after": 300 }), "fallback"),
        ] {
            let off = refuse(&app, fields);
            assert_eq!((off.status(), off.code()), (409, "feature_off"));
            assert!(off.message().contains(&format!("apps.shop.{setting}`")));
        }
        // Nothing is asked for.
        let plain = read_for(&app, json!({ "only_when_needed": false })).unwrap();
        assert_eq!(plain.options, None);

        app.only_when_needed = Some(crate::config::OnlyWhenNeededConfig {
            wait: Duration::from_secs(10),
            online_for: Duration::from_secs(120),
            realtime_secrets: None,
        });
        app.fallback = Some(crate::config::FallbackConfig {});
        let fields = json!({ "only_when_needed": true, "fallback_after": 300, "expires_in": 11 });
        let options = read_for(&app, fields).unwrap().options.unwrap();
        assert!(options.only_when_needed);
        assert_eq!(options.fallback_after, Some(300));
        for wrong in [
            json!({ "fallback_after": 59 }),
            json!({ "fallback_after": 86_401 }),
            // It would expire before the end of the wait.
            json!({ "only_when_needed": true, "expires_in": 10 }),
        ] {
            assert_eq!(refuse(&app, wrong).status(), 422);
        }
    }
}
