//! "Only when needed" and fallback rules (Phase 4B).

use crate::api::error::ApiError;

/// Stub until Phase 4B checks `only_when_needed` and `fallback_after`.
pub fn check() -> Result<(), ApiError> {
    Err(ApiError::invalid_request(
        "only_when_needed and fallback_after are not available yet",
    ))
}
