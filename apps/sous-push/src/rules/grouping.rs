//! Notification grouping rule (S2, Phase 3E).

use super::UserCounters;
use crate::{api::error::ApiError, config::GroupingConfig, message::Message, model::Millis};

/// Stub until Phase 3E checks the `group` field of a message.
pub fn check() -> Result<(), ApiError> {
    Err(ApiError::invalid_request("group is not available yet"))
}

/// Returns the end of an open grouping window if the message should wait to be combined.
/// Stub until Phase 3E.
pub fn ask(
    _message: &Message,
    _config: Option<&GroupingConfig>,
    _counters: &UserCounters,
    _now: Millis,
) -> Option<Millis> {
    None
}
