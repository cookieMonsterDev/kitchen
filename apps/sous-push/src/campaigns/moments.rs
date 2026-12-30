//! Grouping of IANA time zones by local-time campaign moments (S2, Phase 2C).

use jiff::tz::TimeZone;

use crate::{audience::Zones, model::Millis};

/// Groups time zones by when `local` occurs. Stub until Phase 2C: returns one moment at `now`.
pub fn moments(_local: &str, _default_zone: &TimeZone, now: Millis) -> Vec<(Millis, Zones)> {
    vec![(now, Zones::default())]
}
