//! Per-user frequency limits rule (S2, Phase 3E).

use super::UserCounters;
use crate::{config::LimitConfig, message::Message, model::Millis};

/// Returns `true` when the user has already reached a configured frequency limit.
/// Stub until Phase 3E.
pub fn ask(
    _message: &Message,
    _limits: &[LimitConfig],
    _counters: &UserCounters,
    _now: Millis,
) -> bool {
    false
}
