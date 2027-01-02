//! Notification grouping rule (Rule 9, Phase 3E).
//!
//! Within a group's rolling window:
//! - The first message (`count == 1`) sends immediately with its original content.
//! - Subsequent messages (`count > 1`) wait (`Reason::Grouping`) until `window_start + window_ms`.
//! - Newer messages in the same group share its deterministic `replace_id`, replacing earlier
//!   waiting messages as `Reason::Combined`.
//! - When the window ends, the surviving message wakes up, rolls `window_start` while preserving
//!   `count` (so consecutive active windows continue accumulating), and renders using
//!   `Variant.grouped = Some(count)`.

use std::collections::BTreeMap;

use super::UserCounters;
use crate::{
    api::error::ApiError,
    config::{App, Feature, GroupingConfig},
    message::Message,
    model::{Millis, millis},
};

/// Maximum length of a `group` key in bytes.
pub const MAX_GROUP_BYTES: usize = 128;

/// Counter key in `user_counters` for a notification group.
pub fn counter_name(group: &str) -> Box<str> {
    format!("group:{group}").into()
}

/// Validates the `group` field on `POST /messages` and `POST /messages/preview`.
pub fn check(
    app: &App,
    group: &str,
    has_replace_key: bool,
    is_silent: bool,
) -> Result<(), ApiError> {
    if !app.is_on(Feature::Grouping) {
        return Err(ApiError::feature_off(
            "grouping",
            &app.name,
            Feature::Grouping.setting(),
        ));
    }
    if group.is_empty() || group.len() > MAX_GROUP_BYTES {
        return Err(ApiError::invalid_request(format!(
            "group must have 1 to {MAX_GROUP_BYTES} bytes"
        )));
    }
    if group.as_bytes().contains(&0) {
        return Err(ApiError::invalid_request("group must not have U+0000"));
    }
    if has_replace_key {
        return Err(ApiError::invalid_request(
            "cannot combine group with replace_key",
        ));
    }
    if is_silent {
        return Err(ApiError::invalid_request(
            "a silent message cannot use group",
        ));
    }
    Ok(())
}

/// Returns the end of an open grouping window if `message` should wait to be combined.
///
/// - When `was_grouping_wait` is `true`, this message is waking from its own grouping wait and
///   must send now (returns `None`).
/// - When `count <= 1`, this is the first message of the group in a fresh window and sends
///   immediately (returns `None`).
/// - Otherwise (`count > 1` and `window_start + window > now`), returns `Some(window_start + window)`.
pub fn ask(
    message: &Message,
    config: Option<&GroupingConfig>,
    counters: &UserCounters,
    was_grouping_wait: bool,
    now: Millis,
) -> Option<Millis> {
    if was_grouping_wait {
        return None;
    }
    let config = config?;
    let group = message.options.as_deref()?.group.as_deref()?;
    let counter = counters.get(counter_name(group).as_ref())?;
    let until = counter.window_start.saturating_add(millis(config.window));
    (counter.count > 1 && until > now).then_some(until)
}

/// Returns `Some(count)` when `message` should be rendered as a combined group notification
/// (waking from a grouping wait with more than one message in the group).
pub fn grouped_count(
    message: &Message,
    config: Option<&GroupingConfig>,
    counters: &UserCounters,
    was_grouping_wait: bool,
) -> Option<u32> {
    if !was_grouping_wait {
        return None;
    }
    config?;
    let group = message.options.as_deref()?.group.as_deref()?;
    let counter = counters.get(counter_name(group).as_ref())?;
    (counter.count > 1).then_some(counter.count)
}

/// Selects the best language key in `texts` for a device language tag (exact match -> primary
/// subtag -> app fallback language -> `"en"` -> first configured language).
pub fn match_language<'a>(
    texts: &'a BTreeMap<Box<str>, Box<str>>,
    device_language: Option<&str>,
    fallback_language: Option<&str>,
) -> Option<&'a str> {
    if texts.is_empty() {
        return None;
    }
    if let Some(wanted) = device_language {
        if let Some((key, _)) = texts
            .iter()
            .find(|(tag, _)| tag.eq_ignore_ascii_case(wanted))
        {
            return Some(key);
        }
        if let Some((primary, _)) = wanted.split_once('-')
            && let Some((key, _)) = texts
                .iter()
                .find(|(tag, _)| tag.eq_ignore_ascii_case(primary))
        {
            return Some(key);
        }
    }
    if let Some(fallback) = fallback_language
        && let Some((key, _)) = texts
            .iter()
            .find(|(tag, _)| tag.eq_ignore_ascii_case(fallback))
    {
        return Some(key);
    }
    if let Some((key, _)) = texts.iter().find(|(tag, _)| tag.eq_ignore_ascii_case("en")) {
        return Some(key);
    }
    texts.keys().next().map(AsRef::as_ref)
}

/// Renders the configured grouped notification text for `language` by replacing `{{ count }}`
/// placeholders with `count`.
pub fn render_text(
    texts: &BTreeMap<Box<str>, Box<str>>,
    language: Option<&str>,
    fallback_language: Option<&str>,
    count: u32,
) -> String {
    let template = match_language(texts, language, fallback_language)
        .and_then(|key| texts.get(key))
        .map(AsRef::as_ref);
    match template {
        Some(template) => substitute_count(template, count),
        None => format!("{count} new messages"),
    }
}

/// Replaces `{{ count }}` (with optional ASCII whitespace around `count`) in a single pass.
fn substitute_count(template: &str, count: u32) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(template.len() + digits.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("}}") {
            let inner = after_open[..end].trim();
            if inner == "count" {
                out.push_str(&digits);
            } else {
                out.push_str(&rest[start..start + 2 + end + 2]);
            }
            rest = &after_open[end + 2..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        message::Options,
        store::Counter,
        testing::{APP, message, user},
    };

    const NOW: Millis = 1_798_538_400_000;

    fn cfg() -> GroupingConfig {
        GroupingConfig {
            window: Duration::from_secs(30),
            text: BTreeMap::from([
                ("en".into(), "{{ count }} new messages".into()),
                ("de".into(), "{{ count }} neue Nachrichten".into()),
            ]),
        }
    }

    fn grouped_msg(group: &str) -> Message {
        let mut msg = message([user("ann")]);
        msg.options = Some(Box::new(Options {
            group: Some(group.into()),
            ..Options::default()
        }));
        msg
    }

    fn with_counter(group: &str, window_start: Millis, count: u32) -> UserCounters {
        [(
            counter_name(group),
            Counter {
                window_start,
                count,
                last_source: None,
            },
        )]
        .into_iter()
        .collect()
    }

    #[test]
    fn check_rejects_feature_off_and_invalid_combinations() {
        let mut app = App::for_tests(APP);
        let err = check(&app, "chat-1", false, false).unwrap_err();
        assert_eq!((err.status(), err.code()), (409, "feature_off"));
        assert!(err.message().contains("apps.shop.grouping"));

        app.grouping = Some(cfg());
        assert!(check(&app, "chat-1", false, false).is_ok());
        assert_eq!(check(&app, "", false, false).unwrap_err().status(), 422);
        assert_eq!(
            check(&app, "chat-1", true, false).unwrap_err().status(),
            422
        );
        assert_eq!(
            check(&app, "chat-1", false, true).unwrap_err().status(),
            422
        );
    }

    #[test]
    fn first_message_sends_subsequent_wait_and_waking_message_renders_count() {
        let config = cfg();
        let msg = grouped_msg("chat-12");

        // First message (count = 1) -> sends immediately with original text.
        let c1 = with_counter("chat-12", NOW, 1);
        assert_eq!(ask(&msg, Some(&config), &c1, false, NOW), None);
        assert_eq!(grouped_count(&msg, Some(&config), &c1, false), None);

        // Second message in open window (count = 2) -> waits until NOW + 30s.
        let c2 = with_counter("chat-12", NOW, 2);
        assert_eq!(
            ask(&msg, Some(&config), &c2, false, NOW + 5_000),
            Some(NOW + 30_000)
        );

        // Waking message at NOW + 30s (count = 3) -> sends now with grouped_count = Some(3).
        let c3 = with_counter("chat-12", NOW + 30_000, 3);
        assert_eq!(ask(&msg, Some(&config), &c3, true, NOW + 30_000), None);
        assert_eq!(grouped_count(&msg, Some(&config), &c3, true), Some(3));
    }

    #[test]
    fn selects_language_with_region_and_fallback_and_substitutes_count() {
        let config = cfg();
        assert_eq!(
            render_text(&config.text, Some("de-CH"), Some("en"), 5),
            "5 neue Nachrichten"
        );
        assert_eq!(
            render_text(&config.text, Some("de"), Some("en"), 5),
            "5 neue Nachrichten"
        );
        assert_eq!(
            render_text(&config.text, Some("fr"), Some("en"), 5),
            "5 new messages"
        );
        assert_eq!(
            render_text(&config.text, None, Some("de"), 12),
            "12 neue Nachrichten"
        );
    }
}
