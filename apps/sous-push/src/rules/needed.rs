//! "Only when needed" and fallback rules (S2, Phase 4B).

use crate::{
    api::error::ApiError, config::OnlyWhenNeededConfig, decision::NeededState, message::Message,
    model::Millis, store::UserRow,
};

/// Stub until Phase 4B checks `only_when_needed` and `fallback_after`.
pub fn check() -> Result<(), ApiError> {
    Err(ApiError::invalid_request(
        "only_when_needed and fallback_after are not available yet",
    ))
}

/// Evaluates the "only when needed" rule for a user. Stub until Phase 4B: always returns `Send`.
pub fn state(
    _message: &Message,
    _config: Option<&OnlyWhenNeededConfig>,
    _row: Option<&UserRow>,
    _now: Millis,
) -> NeededState {
    NeededState::Send
}
