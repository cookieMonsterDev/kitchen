//! Parsing and validation of `send_at` and `send_at_local`.

use jiff::Timestamp;

use super::error::ApiError;
use crate::{
    message::Options,
    model::Millis,
    rules::local_time::{parse_local, to_millis},
};

/// Maximum scheduling horizon in days.
pub const MAX_AHEAD_DAYS: i64 = 365;
const MAX_AHEAD_MS: Millis = MAX_AHEAD_DAYS * 86_400_000;
const MAX_TIME_BYTES: usize = 64;

/// Validated scheduling options for a message or campaign.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schedule {
    pub send_at: Option<Millis>,
    pub send_at_local: Option<Box<str>>,
}

impl Schedule {
    /// What the rows of messages keep of it. `None` when it begins now.
    pub fn options(self) -> Option<Options> {
        let is_later = self.send_at.is_some() || self.send_at_local.is_some();
        is_later.then(|| Options {
            send_at: self.send_at,
            send_at_local: self.send_at_local,
            ..Options::default()
        })
    }
}

/// Validates optional `send_at` (RFC 3339 timestamp with UTC offset) and `send_at_local` (wall-clock
/// date-time without offset) against `now`.
pub fn check(
    send_at: Option<&str>,
    send_at_local: Option<&str>,
    now: Millis,
) -> Result<Schedule, ApiError> {
    if send_at.is_some() && send_at_local.is_some() {
        return Err(ApiError::invalid_request(
            "set either `send_at` or `send_at_local`, not both",
        ));
    }
    if let Some(text) = send_at {
        if text.is_empty() || text.len() > MAX_TIME_BYTES || text.as_bytes().contains(&0) {
            return Err(ApiError::invalid_request(
                "send_at must be a time such as 2027-01-05T09:00:00Z",
            ));
        }
        let parsed: Timestamp = text.parse().map_err(|_| {
            ApiError::invalid_request("send_at must be a time such as 2027-01-05T09:00:00Z")
        })?;
        let at = parsed.as_millisecond();
        if at > now.saturating_add(MAX_AHEAD_MS) {
            return Err(ApiError::invalid_request(format!(
                "send_at can be at most {MAX_AHEAD_DAYS} days ahead"
            )));
        }
        return Ok(Schedule {
            send_at: Some(at),
            send_at_local: None,
        });
    }
    if let Some(text) = send_at_local {
        let Some(dt) = parse_local(text) else {
            return Err(ApiError::invalid_request(
                "send_at_local must be a local date and time without an offset such as \
                 2027-01-05T09:00",
            ));
        };
        let utc = to_millis(dt, &jiff::tz::TimeZone::UTC);
        if utc > now.saturating_add(MAX_AHEAD_MS) {
            return Err(ApiError::invalid_request(format!(
                "send_at_local can be at most {MAX_AHEAD_DAYS} days ahead"
            )));
        }
        return Ok(Schedule {
            send_at: None,
            send_at_local: Some(text.into()),
        });
    }
    Ok(Schedule::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(iso: &str) -> Millis {
        iso.parse::<Timestamp>().unwrap().as_millisecond()
    }

    #[test]
    fn validates_send_at_and_send_at_local() {
        let now = ts("2027-01-01T00:00:00Z");

        assert_eq!(check(None, None, now).unwrap(), Schedule::default());

        let fixed = check(Some("2027-01-05T09:00:00Z"), None, now).unwrap();
        assert_eq!(fixed.send_at, Some(ts("2027-01-05T09:00:00Z")));
        assert_eq!(fixed.send_at_local, None);

        // Offset timestamps also parse to their UTC millisecond.
        let with_offset = check(Some("2027-01-05T11:00:00+02:00"), None, now).unwrap();
        assert_eq!(with_offset.send_at, Some(ts("2027-01-05T09:00:00Z")));

        let local = check(None, Some("2027-01-05T09:00"), now).unwrap();
        assert_eq!(local.send_at, None);
        assert_eq!(local.send_at_local.as_deref(), Some("2027-01-05T09:00"));

        // Exact 365-day boundary is accepted; 365 days + 1 second is rejected.
        assert!(check(Some("2028-01-01T00:00:00Z"), None, now).is_ok());
        assert!(check(Some("2028-01-01T00:00:01Z"), None, now).is_err());
        assert!(check(None, Some("2028-01-01T00:00:00"), now).is_ok());
        assert!(check(None, Some("2028-01-01T00:00:01"), now).is_err());
    }

    #[test]
    fn rejects_both_set_and_bad_formats_without_quoting() {
        let now = ts("2027-01-01T00:00:00Z");
        let both = check(Some("2027-01-05T09:00:00Z"), Some("2027-01-05T09:00"), now).unwrap_err();
        assert_eq!(both.status(), 422);
        assert!(both.message().contains("not both"));

        let secret = "hunter2";
        for (send_at, send_at_local) in [
            (Some(secret), None),
            (Some("2027-01-05T09:00"), None),
            (Some("2027-01-05T09:00:00Z\0"), None),
            (None, Some(secret)),
            (None, Some("2027-01-05T09:00:00Z")),
            (None, Some("2027-01-05T09:00+01:00")),
            (None, Some("2027-01-05")),
        ] {
            let error = check(send_at, send_at_local, now).unwrap_err();
            assert_eq!(error.status(), 422);
            assert!(!error.message().contains(secret), "{error:?}");
        }
    }
}
