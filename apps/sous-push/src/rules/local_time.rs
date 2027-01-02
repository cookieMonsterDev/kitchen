//! Local-time and fixed-time scheduling rule (`send_at` and `send_at_local`) (Phase 2C).

use jiff::{
    Timestamp,
    civil::{Date, DateTime, Time},
    tz::TimeZone,
};

use crate::{message::Message, model::Millis};

/// A local-time moment that passed less than this long ago is sent immediately; one that passed
/// this long ago or earlier moves to the next day.
pub const PAST_GRACE_MS: Millis = 3_600_000;

const MAX_LOCAL_BYTES: usize = 64;

/// Parses a strict wall-clock local date-time without a UTC offset (`YYYY-MM-DDTHH:MM`,
/// `YYYY-MM-DDTHH:MM:SS`, or with fractional seconds). Rejects offsets (`Z`, `+`, `-` after `T`),
/// spaces, and NUL bytes.
pub fn parse_local(text: &str) -> Option<DateTime> {
    if text.is_empty() || text.len() > MAX_LOCAL_BYTES || text.as_bytes().contains(&0) {
        return None;
    }
    let (date_part, time_part) = text.split_once('T')?;
    if date_part.len() != 10 {
        return None;
    }
    if time_part.len() < 5
        || time_part.bytes().any(|b| {
            matches!(
                b,
                b'Z' | b'z' | b'+' | b'-' | b'[' | b' ' | b'\t' | b'\r' | b'\n'
            )
        })
    {
        return None;
    }
    let date: Date = date_part.parse().ok()?;
    let time: Time = time_part.parse().ok()?;
    Some(date.to_datetime(time))
}

/// Converts a wall-clock `DateTime` in `zone` to UTC milliseconds using
/// `Disambiguation::Compatible` (non-existent spring-forward times move forward; ambiguous
/// fall-back times pick the first occurrence).
pub fn to_millis(local: DateTime, zone: &TimeZone) -> Millis {
    let resolved = if zone.is_unknown() {
        TimeZone::UTC
            .to_ambiguous_zoned_datetime(local)
            .compatible()
    } else {
        zone.to_ambiguous_zoned_datetime(local).compatible()
    };
    resolved
        .map(|zoned| zoned.timestamp().as_millisecond())
        .unwrap_or_else(|_| {
            TimeZone::UTC
                .to_ambiguous_zoned_datetime(local)
                .compatible()
                .map_or(0, |zoned| zoned.timestamp().as_millisecond())
        })
}

/// Resolves a local wall-clock time `local` in `zone` relative to `reference` (message creation
/// time or campaign start):
/// - If the moment is in the future (`> reference`), returns it.
/// - If it passed less than 1 hour before `reference`, returns `reference` (send now).
/// - Otherwise (passed 1 hour or more ago), moves to the next day (at the same local wall-clock
///   time in `zone`).
pub fn resolve_local(local: DateTime, zone: &TimeZone, reference: Millis) -> Millis {
    let zone = if zone.is_unknown() {
        &TimeZone::UTC
    } else {
        zone
    };
    let at = to_millis(local, zone);
    if at > reference {
        return at;
    }
    if reference - at < PAST_GRACE_MS {
        return reference;
    }
    // Passed 1 h or more ago: try the calendar day after `local.date()`.
    if let Ok(next_date) = local.date().tomorrow() {
        let next_at = to_millis(next_date.to_datetime(local.time()), zone);
        if next_at > reference {
            return next_at;
        }
        if reference - next_at < PAST_GRACE_MS {
            return reference;
        }
    }
    // If `local` was more than a day behind `reference` in this zone (e.g., UTC+14), find the
    // matching local wall-clock time on `reference`'s local date or the day after.
    let ref_date = zone
        .to_datetime(Timestamp::from_millisecond(reference).unwrap_or(Timestamp::UNIX_EPOCH))
        .date();
    let today_at = to_millis(ref_date.to_datetime(local.time()), zone);
    if today_at > reference {
        return today_at;
    }
    if reference - today_at < PAST_GRACE_MS {
        return reference;
    }
    ref_date.tomorrow().map_or(reference, |tomorrow| {
        to_millis(tomorrow.to_datetime(local.time()), zone)
    })
}

/// Returns the UTC timestamp when a scheduled message (`send_at` or `send_at_local`) becomes due
/// in `zone`, or `None` when not scheduled or already due at `now`.
pub fn due_at(message: &Message, zone: &TimeZone, now: Millis) -> Option<Millis> {
    scheduled_for(message, zone).filter(|&at| at > now)
}

/// The time for which a message is scheduled in `zone`, also when it has passed.
pub fn scheduled_for(message: &Message, zone: &TimeZone) -> Option<Millis> {
    let options = message.options.as_deref()?;
    if options.send_at.is_some() {
        return options.send_at;
    }
    let local = parse_local(options.send_at_local.as_deref()?)?;
    Some(resolve_local(local, zone, message.id.created_at()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decision::{Verdict, decide_message, decide_user},
        dispatch::facts_of_for_tests,
        message::{Message, Options},
        model::MessageId,
        reason::Reason,
        rules::{AppRules, UserCounters},
        testing::{apns, device, message, user},
    };

    fn ts(iso: &str) -> Millis {
        iso.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn tz(name: &str) -> TimeZone {
        TimeZone::get(name).unwrap()
    }

    fn scheduled_local(local: &str, created_at: Millis, lifetime_ms: Millis) -> Message {
        let mut msg = message([user("ann")]);
        msg.id = MessageId::first_at(created_at);
        msg.expires_at = created_at + lifetime_ms;
        msg.options = Some(Box::new(Options {
            send_at_local: Some(local.into()),
            ..Options::default()
        }));
        msg
    }

    #[test]
    fn parses_strict_local_datetimes_and_rejects_offsets() {
        assert!(parse_local("2027-01-05T09:00").is_some());
        assert!(parse_local("2027-01-05T09:00:30").is_some());
        assert!(parse_local("2027-01-05T09:00:30.123").is_some());
        for bad in [
            "",
            "2027-01-05",
            "09:00",
            "2027-01-05 09:00",
            "2027-01-05T09:00Z",
            "2027-01-05T09:00:00Z",
            "2027-01-05T09:00:00+02:00",
            "2027-01-05T09:00:00-05:00",
            "2027-01-05T09:00[Europe/Berlin]",
            "2027-02-30T09:00",
            "2027-01-05T25:00",
            "2027-01-05T09:00\0",
        ] {
            assert!(parse_local(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn handles_dst_spring_forward_and_fall_back_in_three_zones() {
        // America/New_York: 2027-03-14 springs 02:00 -> 03:00 (EST -5 -> EDT -4)
        //                   2027-11-07 falls  02:00 -> 01:00 (EDT -4 -> EST -5)
        let ny = tz("America/New_York");
        assert_eq!(
            to_millis(parse_local("2027-03-14T02:30").unwrap(), &ny),
            ts("2027-03-14T07:30:00Z"), // moved forward to 03:30 EDT
        );
        assert_eq!(
            to_millis(parse_local("2027-11-07T01:30").unwrap(), &ny),
            ts("2027-11-07T05:30:00Z"), // first occurrence: 01:30 EDT (-04:00)
        );

        // Europe/Berlin: 2027-03-28 springs 02:00 -> 03:00 (CET +1 -> CEST +2)
        //                2027-10-31 falls  03:00 -> 02:00 (CEST +2 -> CET +1)
        let berlin = tz("Europe/Berlin");
        assert_eq!(
            to_millis(parse_local("2027-03-28T02:30").unwrap(), &berlin),
            ts("2027-03-28T01:30:00Z"), // moved forward to 03:30 CEST (+02:00)
        );
        assert_eq!(
            to_millis(parse_local("2027-10-31T02:30").unwrap(), &berlin),
            ts("2027-10-31T00:30:00Z"), // first occurrence: 02:30 CEST (+02:00)
        );

        // Australia/Sydney: 2027-10-03 springs 02:00 -> 03:00 (AEST +10 -> AEDT +11)
        //                   2027-04-04 falls  03:00 -> 02:00 (AEDT +11 -> AEST +10)
        let sydney = tz("Australia/Sydney");
        assert_eq!(
            to_millis(parse_local("2027-10-03T02:30").unwrap(), &sydney),
            ts("2027-10-02T16:30:00Z"), // moved forward to 03:30 AEDT (+11:00)
        );
        assert_eq!(
            to_millis(parse_local("2027-04-04T02:30").unwrap(), &sydney),
            ts("2027-04-03T15:30:00Z"), // first occurrence: 02:30 AEDT (+11:00)
        );
    }

    #[test]
    fn handles_half_hour_and_45_minute_time_zones() {
        let kolkata = tz("Asia/Kolkata"); // UTC+05:30
        let kathmandu = tz("Asia/Kathmandu"); // UTC+05:45
        let dt = parse_local("2027-01-05T09:00").unwrap();
        assert_eq!(to_millis(dt, &kolkata), ts("2027-01-05T03:30:00Z"));
        assert_eq!(to_millis(dt, &kathmandu), ts("2027-01-05T03:15:00Z"));
    }

    #[test]
    fn applies_one_hour_grace_and_next_day_rollover() {
        let created_at = ts("2027-01-05T08:30:00Z");
        let msg = scheduled_local("2027-01-05T09:00", created_at, 48 * 3_600_000);

        // New York (UTC-5): 09:00 EST = 14:00Z -> waits until 14:00Z.
        assert_eq!(
            due_at(&msg, &tz("America/New_York"), created_at),
            Some(ts("2027-01-05T14:00:00Z"))
        );

        // Berlin (UTC+1): 09:00 CET = 08:00Z, passed 30m ago (< 1h) -> send now (None).
        assert_eq!(due_at(&msg, &tz("Europe/Berlin"), created_at), None);

        // Exact 1h boundary: 08:30Z with 09:30 in Berlin (08:30Z) -> 0m ago -> send now.
        // 08:30Z with 08:30 in Berlin (07:30Z) -> exactly 60m ago (>= 1h) -> next day!
        let boundary = scheduled_local("2027-01-05T08:30", created_at, 48 * 3_600_000);
        assert_eq!(
            due_at(&boundary, &tz("Europe/Berlin"), created_at),
            Some(ts("2027-01-06T07:30:00Z"))
        );

        // Tokyo (UTC+9): 09:00 JST = 00:00Z, passed 8.5h ago (>= 1h) -> next day 2027-01-06T00:00Z.
        assert_eq!(
            due_at(&msg, &tz("Asia/Tokyo"), created_at),
            Some(ts("2027-01-06T00:00:00Z"))
        );

        // When woken up 2 hours late (downtime), still sends now instead of rolling another day.
        assert_eq!(
            due_at(&msg, &tz("Asia/Tokyo"), ts("2027-01-06T02:00:00Z")),
            None
        );
    }

    #[test]
    fn unknown_zone_falls_back_to_app_zone_and_utc() {
        let created_at = ts("2027-01-05T08:00:00Z");
        let msg = scheduled_local("2027-01-05T09:00", created_at, 48 * 3_600_000);

        let mut dev = device("ann", "phone", apns("a1"));
        dev.time_zone = Some("Mars/Olympus".into());
        let devices = [dev];
        let app_rules = AppRules {
            time_zone: tz("America/New_York"),
            ..AppRules::default()
        };
        let facts = app_rules.facts(
            &msg,
            &devices,
            None,
            None,
            &UserCounters::new(),
            false,
            false,
            created_at,
        );
        // Falls back to app's America/New_York -> 14:00Z.
        assert_eq!(facts.local_due_at, Some(ts("2027-01-05T14:00:00Z")));

        // App without custom zone falls back to UTC -> 09:00Z.
        let utc_rules = AppRules::default();
        let facts = utc_rules.facts(
            &msg,
            &devices,
            None,
            None,
            &UserCounters::new(),
            false,
            false,
            created_at,
        );
        assert_eq!(facts.local_due_at, Some(ts("2027-01-05T09:00:00Z")));
    }

    #[test]
    fn fixed_send_at_waits_before_time_and_expiry_counts_from_send_at() {
        let created_at = ts("2027-01-05T08:00:00Z");
        let send_at = ts("2027-01-05T10:00:00Z");
        let mut msg = message([user("ann")]);
        msg.id = MessageId::first_at(created_at);
        msg.options = Some(Box::new(Options {
            send_at: Some(send_at),
            ..Options::default()
        }));
        // 60 seconds lifetime counting from `send_at`.
        msg.expires_at = send_at + 60_000;

        let msg_facts = facts_of_for_tests(&msg, true);
        let rules = AppRules::default();
        let devices = [device("ann", "phone", apns("a1"))];

        // Before `send_at`: message is not expired; user rule returns Wait Scheduled until `send_at`.
        assert_eq!(decide_message(&msg_facts, created_at), Verdict::Send);
        let user_facts = rules.facts(
            &msg,
            &devices,
            None,
            None,
            &UserCounters::new(),
            false,
            false,
            created_at,
        );
        assert_eq!(
            decide_user(&msg_facts, &user_facts, created_at),
            Verdict::Wait {
                until: send_at,
                reason: Reason::Scheduled,
            }
        );

        // At `send_at`: due now -> Send.
        assert_eq!(decide_message(&msg_facts, send_at), Verdict::Send);
        let user_facts = rules.facts(
            &msg,
            &devices,
            None,
            None,
            &UserCounters::new(),
            false,
            false,
            send_at,
        );
        assert_eq!(decide_user(&msg_facts, &user_facts, send_at), Verdict::Send);

        // 60 seconds after `send_at`: Expired.
        assert_eq!(
            decide_message(&msg_facts, send_at + 60_000),
            Verdict::End {
                end: crate::decision::End::Expired,
                reason: Reason::Expired,
            }
        );
    }
}
