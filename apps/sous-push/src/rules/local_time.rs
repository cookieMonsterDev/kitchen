//! Local-time scheduling rule (`send_at_local`) (S2, Phase 2C).

use jiff::tz::TimeZone;

use crate::{message::Message, model::Millis};

/// Returns the UTC timestamp when `send_at_local` becomes due in `zone`, or `None` when not set
/// or already due. Stub until Phase 2C.
pub fn due_at(_message: &Message, _zone: &TimeZone, _now: Millis) -> Option<Millis> {
    None
}
