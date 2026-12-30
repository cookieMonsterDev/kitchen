//! Quiet hours rule (S2, Phase 3D).

use std::collections::BTreeMap;

use jiff::tz::TimeZone;

use crate::{
    config::{CategoryConfig, QuietHoursConfig},
    decision::QuietState,
    message::Message,
    model::Millis,
};

/// Evaluates whether `now` falls in quiet hours for `zone`. Stub until Phase 3D.
pub fn until(
    _message: &Message,
    _config: Option<&QuietHoursConfig>,
    _categories: &BTreeMap<Box<str>, CategoryConfig>,
    _zone: &TimeZone,
    _now: Millis,
) -> QuietState {
    QuietState::None
}
