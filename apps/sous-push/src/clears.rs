//! Notifications that a user has read, so that they disappear from the other devices.
//!
//! They are a list in the row of the user in `users`. Every notification of the next day carries it, and
//! nothing is remembered about who has cleared what, because clearing twice does no harm.

use std::{sync::Arc, time::Duration};

use crate::{
    message::{Content, Extras, Message},
    model::{Millis, ReplaceId, millis},
    providers::Prepared,
};

/// How many a user has at most.
pub const MAX: usize = 20;

/// How long notifications carry them.
pub const LIFE: Duration = Duration::from_hours(24);

/// What a user has read and when, the newest first.
pub type Clears = Vec<(ReplaceId, Millis)>;

/// Adds what a user read at this time.
pub fn merge(stored: Clears, new: &[ReplaceId], read_at: Millis, now: Millis) -> Clears {
    let mut all: Clears = new.iter().map(|id| (*id, read_at)).collect();
    all.extend(stored);
    all.retain(|(_, at)| now - at < millis(LIFE));
    // Stable, so of two with the same time the new one comes first.
    all.sort_by_key(|(_, at)| -at);
    let mut merged = Clears::new();
    for (id, at) in all {
        if merged.len() < MAX && !merged.iter().any(|(other, _)| *other == id) {
            merged.push((id, at));
        }
    }
    merged
}

/// When the user read what this message shows.
pub fn read_at(clears: &[(ReplaceId, Millis)], message: &Message) -> Option<Millis> {
    let id = message.replaces();
    let read = clears.iter().find(|(other, _)| *other == id);
    read.map(|(_, at)| *at)
}

/// What a notification clears besides showing itself. `None` when there is nothing, which is the usual
/// case and costs no memory.
pub fn of(
    clears: &[(ReplaceId, Millis)],
    message: &Message,
    is_shown_now: impl Fn(ReplaceId) -> bool,
    now: Millis,
) -> Option<Arc<[ReplaceId]>> {
    let extras = message.content.extras.as_deref();
    // A silent update has the list in its content. A Live Activity has no place for it.
    if clears.is_empty()
        || extras.is_some_and(|extras| !extras.clear.is_empty() || extras.activity.is_some())
    {
        return None;
    }
    let own = message.replaces();
    let is_wanted = |(id, at): &&(ReplaceId, Millis)| {
        now - at < millis(LIFE) && *id != own && !is_shown_now(*id)
    };
    let wanted: Vec<_> = clears.iter().filter(is_wanted).map(|(id, _)| *id).collect();
    (!wanted.is_empty()).then(|| wanted.into())
}

/// As many as fit into a request, the newest ones.
pub fn that_fit<'a>(clears: &'a [ReplaceId], prepared: &Prepared) -> &'a [ReplaceId] {
    const FIELD: usize = r#","clear":[]"#.len();
    /// With the comma after it, which the last one does not have.
    const EACH: usize = r#""0123456789012345678901","#.len();
    let room = (prepared.limit + 1).saturating_sub(prepared.size + FIELD);
    &clears[..clears.len().min(room / EACH)]
}

/// The content of a silent update that clears notifications at once.
pub fn silent_update(clears: Vec<ReplaceId>) -> Content {
    Content {
        extras: Some(Box::new(Extras {
            is_silent: true,
            clear: clears,
            ..Extras::default()
        })),
        ..Content::default()
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http::HeaderMap;

    use super::*;
    use crate::{
        model::MessageId,
        providers::Personal,
        testing::{message, user},
    };

    const NOW: Millis = 1_798_538_400_000;
    const HOUR: Millis = 3_600_000;

    fn id(number: u8) -> ReplaceId {
        ReplaceId([number; 16])
    }

    #[test]
    fn keeps_the_newest_of_a_day() {
        let stored: Clears = (1..=20).map(|n| (id(n), NOW - Millis::from(n))).collect();
        let merged = merge(stored, &[id(7), id(30)], NOW, NOW);
        assert_eq!(merged.len(), MAX);
        assert_eq!(merged[..3], [(id(7), NOW), (id(30), NOW), (id(1), NOW - 1)]);
        assert_eq!(
            merged.iter().filter(|(other, _)| *other == id(7)).count(),
            1
        );
        assert!(!merged.contains(&(id(20), NOW - 20)));

        let old = vec![(id(1), NOW - 23 * HOUR), (id(2), NOW - 24 * HOUR)];
        assert_eq!(merge(old, &[], NOW, NOW), [(id(1), NOW - 23 * HOUR)]);
        // A report that comes late does not make a newer one older.
        let newer = vec![(id(1), NOW)];
        assert_eq!(merge(newer, &[id(1)], NOW - HOUR, NOW), [(id(1), NOW)]);
    }

    #[test]
    fn a_notification_does_not_clear_itself_or_what_is_shown_now() {
        let mut shown = message([user("ann")]);
        let none = |_| false;
        assert_eq!(of(&[], &shown, none, NOW), None);
        let clears = [
            (id(1), NOW),
            (shown.id.into(), NOW),
            (id(2), NOW - 24 * HOUR),
            (id(3), NOW),
        ];
        let list = of(&clears, &shown, none, NOW).unwrap();
        assert_eq!(*list, [id(1), id(3)]);
        let list = of(&clears, &shown, |other| other == id(3), NOW).unwrap();
        assert_eq!(*list, [id(1)]);
        assert_eq!(of(&clears, &shown, |_| true, NOW), None);

        assert_eq!(read_at(&clears, &shown), Some(NOW));
        shown.id = MessageId::new();
        assert_eq!(read_at(&clears, &shown), None);
        shown.replace_id = Some(id(1));
        assert_eq!(read_at(&clears, &shown), Some(NOW));

        shown.content = silent_update(vec![id(9)]);
        assert_eq!(of(&clears, &shown, none, NOW), None);
    }

    #[test]
    fn only_as_many_as_fit_go_with_a_large_message() {
        let clears: Vec<_> = (0..20).map(id).collect();
        let body = Bytes::from_static(br#"{"sous_push":{"id":"1"}}"#);
        for room in 0..=600 {
            let prepared = Prepared {
                id: MessageId::new(),
                expires_at: 0,
                body: body.clone(),
                insert_at: body.len() - 2,
                headers: HeaderMap::new(),
                size: body.len(),
                limit: body.len() + room,
                sealed_plain: None,
            };
            let fitting = that_fit(&clears, &prepared);
            let written = |clears| {
                let personal = Personal {
                    clears,
                    ..Personal::default()
                };
                personal.write(&prepared.body, prepared.insert_at, false)
            };
            assert!(written(fitting).len() <= prepared.limit, "{room}");
            if let Some(more) = clears.get(..=fitting.len()) {
                assert!(written(more).len() > prepared.limit, "{room}");
            }
        }
    }
}
