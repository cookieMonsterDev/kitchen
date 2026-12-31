//! Rule 7, "only when needed": a message waits a moment, and is not sent to a user who is online then.

use jiff::tz::TimeZone;

use super::local_time;
use crate::{
    api::error::ApiError,
    config::{App, Feature, OnlyWhenNeededConfig},
    decision::NeededState,
    message::Message,
    model::{Millis, millis},
    store::UserRow,
};

/// Checks the fields `only_when_needed` and `fallback_after` of a message that lives for `lifetime`.
pub fn check(
    app: &App,
    is_only_when_needed: bool,
    has_fallback: bool,
    lifetime: Millis,
) -> Result<(), ApiError> {
    let feature_off =
        |field, feature: Feature| Err(ApiError::feature_off(field, &app.name, feature.setting()));
    if has_fallback && !app.is_on(Feature::Fallback) {
        return feature_off("fallback_after", Feature::Fallback);
    }
    if !is_only_when_needed {
        return Ok(());
    }
    let Some(config) = &app.only_when_needed else {
        return feature_off("only_when_needed", Feature::OnlyWhenNeeded);
    };
    if lifetime <= millis(config.wait) {
        return Err(ApiError::invalid_request(format!(
            "expires_in must be more than {} seconds, for which a message with only_when_needed waits",
            config.wait.as_secs()
        )));
    }
    Ok(())
}

/// The wait begins when the message is due. Whether the user is online counts at its end.
pub fn state(
    message: &Message,
    config: Option<&OnlyWhenNeededConfig>,
    row: Option<&UserRow>,
    zone: &TimeZone,
    now: Millis,
) -> NeededState {
    let is_asked = message
        .options
        .as_deref()
        .is_some_and(|options| options.only_when_needed);
    let Some(config) = config.filter(|_| is_asked) else {
        return NeededState::Send;
    };
    // A time that had passed already when the message came is now.
    let due_at = message
        .id
        .created_at()
        .max(local_time::scheduled_for(message, zone).unwrap_or_default());
    let until = due_at + millis(config.wait);
    if until > now {
        NeededState::WaitUntil(until)
    } else if row.is_some_and(|row| is_online(row, now)) {
        NeededState::Online
    } else {
        NeededState::Send
    }
}

/// A user of whom nothing was heard for too long counts as offline.
fn is_online(row: &UserRow, now: Millis) -> bool {
    row.online == Some(true) && row.online_until.is_some_and(|until| until > now)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::Duration};

    use super::*;
    use crate::{
        message::Options,
        model::MessageId,
        testing::{APP, message, user},
    };

    const CREATED: Millis = 1_798_538_400_000;

    fn config() -> OnlyWhenNeededConfig {
        OnlyWhenNeededConfig {
            wait: Duration::from_secs(10),
            online_for: Duration::from_secs(120),
            realtime_secrets: None,
        }
    }

    fn asked(options: Options) -> Message {
        Message {
            id: MessageId::first_at(CREATED),
            options: Some(Box::new(Options {
                only_when_needed: true,
                ..options
            })),
            ..message([user("ann")])
        }
    }

    fn row(online: bool, online_until: Millis) -> UserRow {
        UserRow {
            app: APP.into(),
            user: "ann".into(),
            preferences: BTreeMap::new(),
            online: Some(online),
            status_at: Some(CREATED),
            online_until: Some(online_until),
            clears: Vec::new(),
        }
    }

    fn state_of(message: &Message, row: Option<&UserRow>, now: Millis) -> NeededState {
        state(message, Some(&config()), row, &TimeZone::UTC, now)
    }

    #[test]
    fn waits_first_and_then_asks_whether_the_user_is_online() {
        let message = asked(Options::default());
        let online = row(true, CREATED + 20_000);
        for row in [None, Some(&online)] {
            let state = state_of(&message, row, CREATED + 9_999);
            assert_eq!(state, NeededState::WaitUntil(CREATED + 10_000));
        }
        let end = CREATED + 10_000;
        assert_eq!(state_of(&message, Some(&online), end), NeededState::Online);
        let offline = row(false, CREATED + 20_000);
        for row in [None, Some(&offline)] {
            assert_eq!(state_of(&message, row, end), NeededState::Send);
        }
    }

    #[test]
    fn a_status_that_is_too_old_does_not_count() {
        let message = asked(Options::default());
        let lost = row(true, CREATED + 10_000);
        let state = state_of(&message, Some(&lost), CREATED + 10_000);
        assert_eq!(state, NeededState::Send);
    }

    #[test]
    fn the_wait_of_a_scheduled_message_begins_when_it_is_due() {
        let send_at = CREATED + 60_000;
        let fixed = asked(Options {
            send_at: Some(send_at),
            ..Options::default()
        });
        // 2026-12-29T10:00:00Z was the start, so this is an hour later in UTC.
        let local = asked(Options {
            send_at_local: Some("2026-12-29T11:00".into()),
            ..Options::default()
        });
        for (message, due_at) in [(fixed, send_at), (local, CREATED + 3_600_000)] {
            let state = state_of(&message, None, due_at);
            assert_eq!(state, NeededState::WaitUntil(due_at + 10_000));
            let state = state_of(&message, None, due_at + 10_000);
            assert_eq!(state, NeededState::Send);
        }
    }

    #[test]
    fn nothing_waits_unless_it_was_asked_for_and_is_on() {
        let online = row(true, CREATED + 20_000);
        let plain = Message {
            id: MessageId::first_at(CREATED),
            ..message([user("ann")])
        };
        let state = state_of(&plain, Some(&online), CREATED);
        assert_eq!(state, NeededState::Send);
        let asked = asked(Options::default());
        let state = super::state(&asked, None, Some(&online), &TimeZone::UTC, CREATED);
        assert_eq!(state, NeededState::Send);
    }
}
