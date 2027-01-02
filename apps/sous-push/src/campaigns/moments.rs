//! Grouping of IANA time zones by local-time campaign moments (Phase 2C).

use std::collections::BTreeMap;

use jiff::tz::{Offset, TimeZone};

use crate::{
    audience::Zones,
    model::Millis,
    rules::local_time::{PAST_GRACE_MS, parse_local, resolve_local},
};

/// Groups all IANA time zones in the bundled tzdb by the exact UTC millisecond when `local` occurs,
/// using `Disambiguation::Compatible` and the `< 1 h` / next-day rollover rule from
/// [`crate::rules::local_time::resolve_local`].
///
/// Devices without a registered time zone (or with an unknown zone name) belong to the group of
/// `default_zone` (falling back to UTC when `default_zone` is unknown), represented by `None` in
/// [`Zones::names`].
pub fn moments(local: &str, default_zone: &TimeZone, now: Millis) -> Vec<(Millis, Zones)> {
    let Some(dt) = parse_local(local) else {
        return vec![(now, Zones { names: vec![None] })];
    };
    let default_zone = if default_zone.is_unknown() {
        &TimeZone::UTC
    } else {
        default_zone
    };

    let mut groups: BTreeMap<Millis, Vec<Option<Box<str>>>> = BTreeMap::new();
    let default_at = resolve_local(dt, default_zone, now);
    groups.entry(default_at).or_default().push(None);

    for name in jiff::tz::db().available() {
        let name = name.as_str();
        let Ok(zone) = TimeZone::get(name) else {
            continue;
        };
        if zone.is_unknown() {
            continue;
        }
        let at = resolve_local(dt, &zone, now);
        groups.entry(at).or_default().push(Some(Box::from(name)));
    }

    groups
        .into_iter()
        .map(|(at, mut names)| {
            names.sort_unstable();
            names.dedup();
            (at, Zones { names })
        })
        .collect()
}

/// Fast upper bound on the latest UTC millisecond at which `local` can occur in any time zone on
/// Earth (UTC-12 through UTC+14, in 15-minute increments, plus 1 hour DST margin). Used to compute
/// `Message::expires_at` for direct `send_at_local` messages without iterating the whole tzdb.
pub fn latest_moment(local: &str, now: Millis) -> Millis {
    let Some(dt) = parse_local(local) else {
        return now;
    };
    let mut latest = now;
    // All real-world UTC offsets fall within [-12:00, +14:00] in 15-minute increments.
    for quarter_hours in -48..=56 {
        let offset = Offset::from_seconds(quarter_hours * 900).expect("valid fixed offset");
        let zone = TimeZone::fixed(offset);
        let at = resolve_local(dt, &zone, now);
        // Also consider DST spring-forward shifting a wall-clock time forward by up to 1 hour.
        let with_dst = at.saturating_add(PAST_GRACE_MS);
        if with_dst > latest {
            latest = with_dst;
        }
    }
    latest
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;

    fn ts(iso: &str) -> Millis {
        iso.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn tz(name: &str) -> TimeZone {
        TimeZone::get(name).unwrap()
    }

    fn find_moment(groups: &[(Millis, Zones)], zone: Option<&str>) -> Vec<Millis> {
        groups
            .iter()
            .filter(|(_, zones)| zones.matches(zone))
            .map(|(at, _)| *at)
            .collect()
    }

    #[test]
    fn groups_all_iana_zones_into_compact_moment_buckets() {
        let now = ts("2027-01-05T08:30:00Z");
        let groups = moments("2027-01-05T09:00", &tz("Europe/Berlin"), now);

        // Typically ~38–42 distinct UTC offsets worldwide.
        assert!(
            (25..=50).contains(&groups.len()),
            "unexpected group count: {}",
            groups.len()
        );
        // Sorted strictly ascending by timestamp.
        assert!(groups.windows(2).all(|pair| pair[0].0 < pair[1].0));

        // New York (UTC-5): future -> 14:00Z.
        assert_eq!(
            find_moment(&groups, Some("America/New_York")),
            [ts("2027-01-05T14:00:00Z")]
        );
        // Berlin (UTC+1): 08:00Z passed 30m ago (< 1h) -> now (08:30Z).
        assert_eq!(find_moment(&groups, Some("Europe/Berlin")), [now]);
        // Missing and unknown zones both fall into Berlin's group (default_zone).
        assert_eq!(find_moment(&groups, None), [now]);
        assert_eq!(find_moment(&groups, Some("Mars/Olympus")), [now]);

        // Tokyo (UTC+9): passed 8.5h ago (>= 1h) -> next day 2027-01-06T00:00Z.
        assert_eq!(
            find_moment(&groups, Some("Asia/Tokyo")),
            [ts("2027-01-06T00:00:00Z")]
        );

        // Half-hour and 45-min zones get distinct moments (both wrapped to next day here).
        assert_eq!(
            find_moment(&groups, Some("Asia/Kolkata")),
            [ts("2027-01-06T03:30:00Z")]
        );
        assert_eq!(
            find_moment(&groups, Some("Asia/Kathmandu")),
            [ts("2027-01-06T03:15:00Z")]
        );

        // `latest_moment` is always >= every grouped moment.
        let max_group = groups.last().unwrap().0;
        assert!(latest_moment("2027-01-05T09:00", now) >= max_group);
    }

    #[test]
    fn handles_dst_spring_forward_and_fall_back_nights() {
        // Spring forward in America/New_York (2027-03-14 02:30 -> 03:30 EDT = 07:30Z).
        let now_ny_spring = ts("2027-03-14T00:00:00Z");
        let groups = moments("2027-03-14T02:30", &TimeZone::UTC, now_ny_spring);
        assert_eq!(
            find_moment(&groups, Some("America/New_York")),
            [ts("2027-03-14T07:30:00Z")]
        );

        // Fall back in America/New_York (2027-11-07 01:30 -> first occurrence 01:30 EDT = 05:30Z).
        let now_ny_fall = ts("2027-11-07T00:00:00Z");
        let groups = moments("2027-11-07T01:30", &TimeZone::UTC, now_ny_fall);
        assert_eq!(
            find_moment(&groups, Some("America/New_York")),
            [ts("2027-11-07T05:30:00Z")]
        );

        // Spring forward in Europe/Berlin (2027-03-28 02:30 -> 03:30 CEST = 01:30Z).
        let now_berlin_spring = ts("2027-03-27T20:00:00Z");
        let groups = moments("2027-03-28T02:30", &TimeZone::UTC, now_berlin_spring);
        assert_eq!(
            find_moment(&groups, Some("Europe/Berlin")),
            [ts("2027-03-28T01:30:00Z")]
        );

        // Fall back in Europe/Berlin (2027-10-31 02:30 -> first occurrence 02:30 CEST = 00:30Z).
        let now_berlin_fall = ts("2027-10-30T20:00:00Z");
        let groups = moments("2027-10-31T02:30", &TimeZone::UTC, now_berlin_fall);
        assert_eq!(
            find_moment(&groups, Some("Europe/Berlin")),
            [ts("2027-10-31T00:30:00Z")]
        );

        // Spring forward in Australia/Sydney (2027-10-03 02:30 -> 03:30 AEDT = 2027-10-02T16:30Z).
        let now_sydney_spring = ts("2027-10-02T10:00:00Z");
        let groups = moments("2027-10-03T02:30", &TimeZone::UTC, now_sydney_spring);
        assert_eq!(
            find_moment(&groups, Some("Australia/Sydney")),
            [ts("2027-10-02T16:30:00Z")]
        );

        // Fall back in Australia/Sydney (2027-04-04 02:30 -> first occurrence 02:30 AEDT = 2027-04-03T15:30Z).
        let now_sydney_fall = ts("2027-04-03T10:00:00Z");
        let groups = moments("2027-04-04T02:30", &TimeZone::UTC, now_sydney_fall);
        assert_eq!(
            find_moment(&groups, Some("Australia/Sydney")),
            [ts("2027-04-03T15:30:00Z")]
        );
    }

    #[test]
    fn half_hour_and_45_minute_zones_are_distinct_when_in_future() {
        let now = ts("2027-01-05T00:00:00Z");
        let groups = moments("2027-01-05T09:00", &TimeZone::UTC, now);
        assert_eq!(
            find_moment(&groups, Some("Asia/Kolkata")),
            [ts("2027-01-05T03:30:00Z")]
        );
        assert_eq!(
            find_moment(&groups, Some("Asia/Kathmandu")),
            [ts("2027-01-05T03:15:00Z")]
        );
        assert_eq!(find_moment(&groups, None), [ts("2027-01-05T09:00:00Z")]);
    }
}
