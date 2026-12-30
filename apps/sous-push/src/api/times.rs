//! Parsing and validation of `send_at` and `send_at_local` (Phase 2C).

use super::error::ApiError;

/// Stub until Phase 2C validates scheduled send times.
pub fn check(_send_at: Option<&str>, _send_at_local: Option<&str>) -> Result<(), ApiError> {
    Err(ApiError::invalid_request(
        "send_at and send_at_local are not available yet",
    ))
}
