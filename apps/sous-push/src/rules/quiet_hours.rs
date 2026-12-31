//! Quiet hours rule (Rule 8, Phase 3D).

use std::collections::BTreeMap;

use jiff::{Timestamp, tz::TimeZone};

use super::local_time::to_millis;
use crate::{
    config::{CategoryConfig, QuietAction, QuietHoursConfig},
    decision::QuietState,
    message::Message,
    model::{Millis, Urgency},
};

/// Evaluates whether `now` falls inside the app's quiet hours in `zone`.
///
/// - Urgent messages always skip quiet hours, and so do silent ones, which wake nobody.
/// - Required categories always skip quiet hours.
/// - If `from == to`, quiet hours never apply.
/// - Handles both overnight (`from > to`, e.g. `22:00..07:00`) and same-day (`from < to`) ranges,
///   resolving boundary times with `Disambiguation::Compatible` across DST transitions.
pub fn until(
    message: &Message,
    config: Option<&QuietHoursConfig>,
    categories: &BTreeMap<Box<str>, CategoryConfig>,
    zone: &TimeZone,
    now: Millis,
) -> QuietState {
    if message.urgency == Urgency::Urgent || message.content.is_silent() {
        return QuietState::None;
    }
    let Some(config) = config else {
        return QuietState::None;
    };
    if config.from == config.to {
        return QuietState::None;
    }
    let category = message.category.as_deref();
    if category
        .and_then(|name| categories.get(name))
        .is_some_and(|entry| entry.is_required)
    {
        return QuietState::None;
    }
    if let Some(listed) = config.categories.as_ref()
        && category.is_none_or(|name| !listed.contains(name))
    {
        return QuietState::None;
    }

    let Some(end) = active_window_end(config, zone, now) else {
        return QuietState::None;
    };
    match config.then {
        QuietAction::Postpone => QuietState::WaitUntil(end),
        QuietAction::Drop => QuietState::Drop,
    }
}

/// Returns the UTC millisecond when the currently active quiet window ends if `now` is inside
/// `[start, end)`, or `None` when `now` is outside quiet hours.
fn active_window_end(config: &QuietHoursConfig, zone: &TimeZone, now: Millis) -> Option<Millis> {
    let zone = if zone.is_unknown() {
        &TimeZone::UTC
    } else {
        zone
    };
    let timestamp = Timestamp::from_millisecond(now).ok()?;
    let today = zone.to_datetime(timestamp).date();
    let days = [today.yesterday().ok(), Some(today), today.tomorrow().ok()];

    if config.from < config.to {
        // Same-day window: [day at from, day at to).
        for day in days.into_iter().flatten() {
            let start = to_millis(day.to_datetime(config.from), zone);
            let end = to_millis(day.to_datetime(config.to), zone);
            if start <= now && now < end {
                return Some(end);
            }
        }
    } else {
        // Overnight window: [day at from, day+1 at to).
        for day in days.into_iter().flatten() {
            let Ok(next_day) = day.tomorrow() else {
                continue;
            };
            let start = to_millis(day.to_datetime(config.from), zone);
            let end = to_millis(next_day.to_datetime(config.to), zone);
            if start <= now && now < end {
                return Some(end);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use jiff::civil::Time;

    use super::*;
    use crate::testing::{message, silent_message, urgent_message, user};

    fn ts(iso: &str) -> Millis {
        iso.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn tz(name: &str) -> TimeZone {
        TimeZone::get(name).unwrap()
    }

    fn clock(hour: i8, minute: i8) -> Time {
        Time::new(hour, minute, 0, 0).unwrap()
    }

    fn quiet(from: (i8, i8), to: (i8, i8), then: QuietAction) -> QuietHoursConfig {
        QuietHoursConfig {
            from: clock(from.0, from.1),
            to: clock(to.0, to.1),
            then,
            categories: None,
        }
    }

    #[test]
    fn overnight_window_postpones_until_morning_and_passes_daytime() {
        let cfg = quiet((22, 0), (7, 0), QuietAction::Postpone);
        let cats = BTreeMap::new();
        let berlin = tz("Europe/Berlin"); // CET (+01:00) in January
        let msg = message([user("ann")]);

        // 21:59 CET -> outside
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &berlin, ts("2027-01-05T20:59:00Z")),
            QuietState::None
        );
        // 22:00 CET -> inside, ends 2027-01-06 07:00 CET (06:00Z)
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &berlin, ts("2027-01-05T21:00:00Z")),
            QuietState::WaitUntil(ts("2027-01-06T06:00:00Z"))
        );
        // 02:30 CET next morning -> still inside, ends 07:00 CET (06:00Z)
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &berlin, ts("2027-01-06T01:30:00Z")),
            QuietState::WaitUntil(ts("2027-01-06T06:00:00Z"))
        );
        // 07:00 CET -> outside (half-open [from, to))
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &berlin, ts("2027-01-06T06:00:00Z")),
            QuietState::None
        );
    }

    #[test]
    fn same_day_window_and_equal_from_to() {
        let same_day = quiet((13, 0), (15, 0), QuietAction::Postpone);
        let cats = BTreeMap::new();
        let utc = TimeZone::UTC;
        let msg = message([user("ann")]);

        assert_eq!(
            until(
                &msg,
                Some(&same_day),
                &cats,
                &utc,
                ts("2027-01-05T12:59:59Z")
            ),
            QuietState::None
        );
        assert_eq!(
            until(
                &msg,
                Some(&same_day),
                &cats,
                &utc,
                ts("2027-01-05T13:00:00Z")
            ),
            QuietState::WaitUntil(ts("2027-01-05T15:00:00Z"))
        );
        assert_eq!(
            until(
                &msg,
                Some(&same_day),
                &cats,
                &utc,
                ts("2027-01-05T15:00:00Z")
            ),
            QuietState::None
        );

        // from == to never applies.
        let empty = quiet((22, 0), (22, 0), QuietAction::Postpone);
        for iso in [
            "2027-01-05T21:59:00Z",
            "2027-01-05T22:00:00Z",
            "2027-01-05T22:01:00Z",
        ] {
            assert_eq!(
                until(&msg, Some(&empty), &cats, &utc, ts(iso)),
                QuietState::None
            );
        }
    }

    #[test]
    fn dst_spring_forward_and_fall_back_across_three_zones() {
        let cfg = quiet((22, 0), (7, 0), QuietAction::Postpone);
        let cats = BTreeMap::new();
        let msg = message([user("ann")]);

        // America/New_York: 2027-03-14 springs 02:00 EST (-5) -> 03:00 EDT (-4)
        let ny = tz("America/New_York");
        // 2027-03-13 23:00 EST = 2027-03-14T04:00Z -> ends 2027-03-14 07:00 EDT = 11:00Z
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &ny, ts("2027-03-14T04:00:00Z")),
            QuietState::WaitUntil(ts("2027-03-14T11:00:00Z"))
        );
        // 2027-11-07 falls 02:00 EDT (-4) -> 01:00 EST (-5)
        // First 01:30 EDT = 05:30Z, second 01:30 EST = 06:30Z -> both end 07:00 EST = 12:00Z
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &ny, ts("2027-11-07T05:30:00Z")),
            QuietState::WaitUntil(ts("2027-11-07T12:00:00Z"))
        );
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &ny, ts("2027-11-07T06:30:00Z")),
            QuietState::WaitUntil(ts("2027-11-07T12:00:00Z"))
        );

        // Europe/Berlin: 2027-03-28 springs 02:00 CET (+1) -> 03:00 CEST (+2)
        let berlin = tz("Europe/Berlin");
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &berlin, ts("2027-03-28T00:30:00Z")),
            QuietState::WaitUntil(ts("2027-03-28T05:00:00Z"))
        );
        // 2027-10-31 falls 03:00 CEST (+2) -> 02:00 CET (+1); non-existent / repeated boundary
        let early_end = quiet((22, 0), (2, 30), QuietAction::Postpone);
        // First 02:15 CEST (00:15Z) waits until first 02:30 CEST (00:30Z)
        assert_eq!(
            until(
                &msg,
                Some(&early_end),
                &cats,
                &berlin,
                ts("2027-10-31T00:15:00Z")
            ),
            QuietState::WaitUntil(ts("2027-10-31T00:30:00Z"))
        );
        // Second 02:15 CET (01:15Z) is AFTER 02:30 CEST (00:30Z) -> outside quiet hours!
        assert_eq!(
            until(
                &msg,
                Some(&early_end),
                &cats,
                &berlin,
                ts("2027-10-31T01:15:00Z")
            ),
            QuietState::None
        );

        // Spring-forward gap: 2027-03-28 02:30 doesn't exist -> resolves to 03:30 CEST (01:30Z)
        assert_eq!(
            until(
                &msg,
                Some(&early_end),
                &cats,
                &berlin,
                ts("2027-03-28T01:15:00Z")
            ),
            QuietState::WaitUntil(ts("2027-03-28T01:30:00Z"))
        );
        assert_eq!(
            until(
                &msg,
                Some(&early_end),
                &cats,
                &berlin,
                ts("2027-03-28T01:30:00Z")
            ),
            QuietState::None
        );

        // Australia/Sydney: 2027-10-03 springs 02:00 AEST (+10) -> 03:00 AEDT (+11)
        let sydney = tz("Australia/Sydney");
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &sydney, ts("2027-10-02T15:30:00Z")),
            QuietState::WaitUntil(ts("2027-10-02T20:00:00Z"))
        );
        // 2027-04-04 falls 03:00 AEDT (+11) -> 02:00 AEST (+10)
        assert_eq!(
            until(&msg, Some(&cfg), &cats, &sydney, ts("2027-04-03T16:30:00Z")),
            QuietState::WaitUntil(ts("2027-04-03T21:00:00Z"))
        );
    }

    #[test]
    fn urgent_required_drop_and_category_filter() {
        let mut cfg = quiet((22, 0), (7, 0), QuietAction::Drop);
        let cats = BTreeMap::from([
            (
                "security".into(),
                CategoryConfig {
                    name: Some("Security".into()),
                    is_required: true,
                    default_on: true,
                },
            ),
            (
                "news".into(),
                CategoryConfig {
                    name: Some("News".into()),
                    is_required: false,
                    default_on: true,
                },
            ),
        ]);
        let night = ts("2027-01-05T23:00:00Z");

        // Urgent bypasses quiet hours.
        let urgent = urgent_message([user("ann")]);
        assert_eq!(
            until(&urgent, Some(&cfg), &cats, &TimeZone::UTC, night),
            QuietState::None
        );

        // A silent update wakes nobody.
        assert_eq!(
            until(&silent_message(), Some(&cfg), &cats, &TimeZone::UTC, night),
            QuietState::None
        );

        // Required category bypasses quiet hours.
        let mut sec = message([user("ann")]);
        sec.category = Some("security".into());
        assert_eq!(
            until(&sec, Some(&cfg), &cats, &TimeZone::UTC, night),
            QuietState::None
        );

        // Drop action drops non-urgent message.
        let mut news = message([user("ann")]);
        news.category = Some("news".into());
        assert_eq!(
            until(&news, Some(&cfg), &cats, &TimeZone::UTC, night),
            QuietState::Drop
        );

        // Category filter restricts quiet hours to listed categories only.
        cfg.categories = Some(BTreeSet::from(["news".into()]));
        assert_eq!(
            until(&news, Some(&cfg), &cats, &TimeZone::UTC, night),
            QuietState::Drop
        );
        let plain = message([user("ann")]);
        assert_eq!(
            until(&plain, Some(&cfg), &cats, &TimeZone::UTC, night),
            QuietState::None
        );
    }
}
