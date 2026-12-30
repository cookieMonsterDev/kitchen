//! Notification grouping rule (Phase 3E).

use crate::api::error::ApiError;

/// Stub until Phase 3E checks the `group` field of a message.
pub fn check() -> Result<(), ApiError> {
    Err(ApiError::invalid_request("group is not available yet"))
}
